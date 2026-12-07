#!/usr/bin/env perl
#
# A pty-master harness: the whole host end of the console-port PTY path, instead
# of a process (`script`) standing in front of one.
#
# Why this exists. Every keystroke-latency number this repo produced before
# 2026-12-06 went through `script(1)` plus a line-following perl filter, and
# docs/wayfinder/guest-scheduler-for-pty/notes/19 retracted all of them: a host-only
# control reproduced 0.9-1.7 s with no cang in the path. The arm was measuring the
# harness. So this file owns the pty outright:
#
#   * it allocates the pty, puts it in raw mode (no echo, no OPOST, no ISIG),
#     sizes it, and spawns the launch with the slave as its stdin *and* stdout -
#     what a terminal emulator does;
#   * it reads the master directly. No typescript, no pipe, no line semantics, so
#     a byte's arrival is timed by the same process, on the same clock, that typed
#     the probe which caused it;
#   * it types probes into the master from a fifo, so the send stamp and the
#     arrival stamp are one clock's arithmetic instead of a join between two logs
#     (notes 15/16 tried that join across the guest's clock and had to discard it);
#   * it keeps the output clock (`bytes=` in a counter file, rewritten atomically)
#     and a bounded rotating capture, so nothing on the measurement path grows
#     without bound.
#
# The response a probe waits for is produced by the thing under test - the kernel's
# line-discipline echo behind a cooked pty, or the payload's own paint. Nothing
# here writes the marker: it counts the bytes it typed and the bytes that came
# back. That is the property note 19 says a round-trip probe must have.
#
# Usage:
#   pty-master.pl --dir DIR [--rows N --cols N] [--class REGEX --width N
#                 [--echo]] [--burst BYTES --burst-after-ms N]
#                 --fifo PATH] [--capture-keep BYTES] [--timeout SECONDS]
#                 [--label NAME] -- COMMAND [ARG...]
#
# Files written into DIR:
#   tap.count     bytes= / probes= / echoes= / rows= / cols= / pty= / [launch_exit=]
#                 rewritten at least every 250 ms, atomically, so a reader never
#                 sees a half-written number (a torn count would read as "output
#                 stopped" in an arm whose purpose is to say whether it did)
#   probes.tsv    seq, token, sent_ms      one line per probe actually written
#   echoes.tsv    token, seen_ms           one line per marker that came back
#   stream.tail   the last --capture-keep bytes of the master, rotated in place
#
# Exit status: 0 once the launch has exited and been reaped, whatever it returned
# (`launch_exit=` carries the code, negative for a signal); the harness is an
# instrument, not a gate. TERM/INT/HUP stops it, signalling and reaping the launch
# first: a session whose parent is gone is a stray VM with a live console port.
use strict;
use warnings;

use Errno qw(EAGAIN EIO);
use Fcntl qw(O_RDWR O_NOCTTY O_NONBLOCK F_GETFL F_SETFL);
use IO::Select;
use POSIX qw(WNOHANG);
use Time::HiRes qw(time sleep);

my %opt = (
    dir          => undef,
    rows         => 24,
    cols         => 80,
    class        => undef,
    width        => 1,
    strip_marker => 1,
    carry        => 8,
    fifo         => undef,
    capture_keep => 4 * 1024 * 1024,
    echo         => 0,
    timeout      => 0,
);
my @cmd;
while (@ARGV) {
    my $a = shift @ARGV;
    last if $a eq '--';
    if    ($a eq '--dir')             { $opt{dir} = shift @ARGV }
    elsif ($a eq '--rows')            { $opt{rows} = int(shift @ARGV) }
    elsif ($a eq '--cols')            { $opt{cols} = int(shift @ARGV) }
    elsif ($a eq '--class')           { $opt{class} = shift @ARGV }
    elsif ($a eq '--width')           { $opt{width} = int(shift @ARGV) }
    elsif ($a eq '--carry')           { $opt{carry} = int(shift @ARGV) }
    elsif ($a eq '--fifo')            { $opt{fifo} = shift @ARGV }
    elsif ($a eq '--capture-keep')    { $opt{capture_keep} = int(shift @ARGV) }
    elsif ($a eq '--timeout')         { $opt{timeout} = int(shift @ARGV) }
    elsif ($a eq '--no-strip-marker') { $opt{strip_marker} = 0 }
    elsif ($a eq '--echo')            { $opt{echo} = 1 }
    elsif ($a eq '--burst')           { $opt{burst} = int(shift @ARGV) }
    elsif ($a eq '--burst-after-ms')  { $opt{burst_after_ms} = int(shift @ARGV) }
    else { die "pty-master.pl: unknown option '$a'\n" }
}
@cmd = @ARGV;
die "pty-master.pl: --dir is required\n" unless defined $opt{dir};
die "pty-master.pl: no command after --\n" unless @cmd;
die "pty-master.pl: --class needs --fifo (probes come from there)\n"
    if defined $opt{class} && !defined $opt{fifo};
die "pty-master.pl: --width must be >= 1\n" if $opt{width} < 1;

# Linux pty/termios constants, spelled out: the only interface this needs is
# ioctl, and every one of these is stable.
use constant TIOCSPTLCK => 0x40045431;    # int *: 0 unlocks the slave
use constant TIOCGPTN   => 0x80045430;    # int *: the slave's number
use constant TCGETS     => 0x5401;
use constant TCSETS     => 0x5402;
use constant TIOCSWINSZ => 0x5414;        # struct winsize {u16 rows, cols, xp, yp}

my $probe_re = defined $opt{class} ? qr/$opt{class}/ : undef;
my $now_ms = sub { int(time() * 1000) };

# --- the pty ------------------------------------------------------------------
#
# /dev/ptmx + unlockpt + TIOCGPTN + /dev/pts/N needs no module (IO::Pty is not
# installed here, and adding a dependency to an instrument is how an instrument
# becomes the measurement).
sub open_pty {
    my ($rows, $cols) = @_;
    sysopen(my $master, '/dev/ptmx', O_RDWR | O_NOCTTY)
        or die "pty-master.pl: cannot open /dev/ptmx: $!\n";
    # ioctl() writes back through its argument, so every buffer must be a variable:
    # a temporary is read-only and perl dies with "Modification of a read-only value".
    my $unlock = pack('V', 0);
    die "pty-master.pl: unlockpt failed\n"
        if ioctl($master, TIOCSPTLCK, $unlock) == -1;
    my $num = pack('V', 0);
    die "pty-master.pl: TIOCGPTN failed\n"
        if ioctl($master, TIOCGPTN, $num) == -1;
    $num = unpack('V', $num);
    sysopen(my $slave, "/dev/pts/$num", O_RDWR | O_NOCTTY)
        or die "pty-master.pl: cannot open /dev/pts/$num: $!\n";

    # Raw, the way a terminal emulator configures its pty: no input translation, no
    # OPOST (otherwise every newline becomes CRLF and the byte count stops being
    # the payload's), no echo. Echo matters most: an echoed probe would come back
    # from the *host's* line discipline in microseconds and be scored as a round
    # trip that never went near the guest.
    my $tio = "\0" x 64;
    die "pty-master.pl: TCGETS failed\n" if ioctl($slave, TCGETS, $tio) == -1;
    substr($tio, 0, 4)  = pack('V', 0);                       # c_iflag
    substr($tio, 4, 4)  = pack('V', 0);                       # c_oflag (no OPOST)
    my $cflag = unpack('V', substr($tio, 8, 4));
    $cflag &= ~0x400;                                         # ~PARENB
    $cflag &= ~0x30;                                          # ~CSIZE
    $cflag |= 0x30;                                           # CS8
    $cflag |= 0x80;                                           # CREAD
    substr($tio, 8, 4)  = pack('V', $cflag);                  # c_cflag
    # `--echo` turns the line discipline's own echo back on, and that is the answer
    # source for the letter-mode probe: a byte typed into a raw pty is never written
    # back, so with every writer busy and no reader there is nothing to stamp the
    # arrival. Leave it off for `ids` mode, where the payload paints the marker
    # itself and an echo would add a second, host-local answer.
    substr($tio, 12, 4) = pack('V', $opt{echo} ? 0x8 : 0);    # c_lflag
    die "pty-master.pl: TCSETS failed\n" if ioctl($slave, TCSETS, $tio) == -1;
    my $winsz = pack('S4', $rows, $cols, 0, 0);
    die "pty-master.pl: TIOCSWINSZ failed\n"
        if ioctl($slave, TIOCSWINSZ, $winsz) == -1;

    return ($master, $slave, $num);
}

my ($master, $slave, $slave_num) = open_pty($opt{rows}, $opt{cols});

# The master is driven non-blocking: a probe typed into a master whose input buffer
# is full must never park the instrument (the same rule the guest pump's input
# thread exists for).
my $oflags = fcntl($master, F_GETFL, 0);
fcntl($master, F_SETFL, $oflags | O_NONBLOCK)
    or die "pty-master.pl: cannot make the master non-blocking: $!\n";

# --- the launch ---------------------------------------------------------------
#
# The slave is the launch's stdin *and* stdout: that is what makes `cang attach`
# (or any payload) believe it is on a terminal, and it is what makes the master the
# single place every byte of output passes through.
my $child = fork;
die "pty-master.pl: fork failed: $!\n" unless defined $child;
if ($child == 0) {
    # POSIX::dup2 takes *numbers*: handing it a lexical handle copies fd 0 to fd 1
    # (the glob stringifies to 0), which silently leaves the payload on the caller's
    # stdout and the master with nothing to read.
    my $sfd = fileno($slave);
    POSIX::dup2($sfd, 0);
    POSIX::dup2($sfd, 1);
    # Nothing else of the harness's may leak into the launch: the master above all,
    # because a child holding the master keeps the pty alive after the payload
    # exits and the harness would never see EOF.
    POSIX::close($_) for 3 .. 64;
    exec { $cmd[0] } @cmd or POSIX::_exit(127);
}
close($slave);

# --- the probe lane -----------------------------------------------------------
#
# O_RDWR, not O_RDONLY: a reader-only open blocks until the arm opens the write
# end, and the arm must not have to race the harness for that. O_RDWR also means
# this handle never sees EOF when the typist stops - the probes stop, the session
# does not.
my $probe_fh;
if (defined $opt{fifo}) {
    sysopen($probe_fh, $opt{fifo}, O_RDWR | O_NONBLOCK)
        or die "pty-master.pl: cannot open the probe fifo $opt{fifo}: $!\n";
}

# --- evidence -----------------------------------------------------------------
open(my $probes_fh, '>', "$opt{dir}/probes.tsv")
    or die "pty-master.pl: $opt{dir}/probes.tsv: $!\n";
open(my $echoes_fh, '>', "$opt{dir}/echoes.tsv")
    or die "pty-master.pl: $opt{dir}/echoes.tsv: $!\n";
my $cap_fh;
if ($opt{capture_keep} > 0) {
    open($cap_fh, '>', "$opt{dir}/stream.tail")
        or die "pty-master.pl: $opt{dir}/stream.tail: $!\n";
}

my $cap_size = 0;
my $bytes    = 0;
my $probes   = 0;
my $echoes   = 0;
my $launch_exit;
my $pending  = '';    # probe bytes read from the fifo, not yet one whole token
my @outgoing;         # tokens the master would not take yet, in send order
my $carry    = '';    # tail of the last chunk, so a marker split across two 64 KiB
                      # reads is still matched
my $stopping = 0;
my $done     = 0;
my $started  = time();
my $last_publish = 0;
# The stdin burst's own state: what was asked for, what the pty took, and when the
# whole of it was accepted.
my @burst;
my $burst_requested = 0;
my $burst_written   = 0;
my $burst_at;
my $burst_ms;
my $burst_fired = 0;

$SIG{TERM} = sub { $stopping = 1 };
$SIG{INT}  = sub { $stopping = 1 };
$SIG{HUP}  = sub { $stopping = 1 };
$SIG{PIPE} = 'IGNORE';

sub decode_status {
    my ($st) = @_;
    return ($st & 127) ? -( $st & 127 ) : ( $st >> 8 );
}

sub publish_count {
    my %f = (bytes => $bytes, probes => $probes, echoes => $echoes,
             rows => $opt{rows}, cols => $opt{cols}, pty => $slave_num);
    if ($burst_requested) {
        $f{burst_bytes} = $burst_requested;
        $f{burst_written} = $burst_written;
        $f{burst_ms} = $burst_ms if defined $burst_ms;
    }
    $f{launch_exit} = $launch_exit if defined $launch_exit;
    my $tmp = "$opt{dir}/tap.count.tmp";
    open(my $fh, '>', $tmp) or return;
    print {$fh} "$_=$f{$_}\n" for sort keys %f;
    close($fh);
    rename($tmp, "$opt{dir}/tap.count") or return;
    $last_publish = time();
}

sub capture {
    my ($chunk) = @_;
    return unless $opt{capture_keep} > 0;
    my $len = length $chunk;
    # Rotate rather than grow: a storm writes gigabytes and this file is evidence,
    # not a transcript. Truncate first, *then* seek to 0, or the next write lands at
    # the old offset and the rotation leaves a sparse hole - the defect that made a
    # truncated `script` typescript read as instant growth of bytes nobody wrote.
    if ($cap_size + $len > $opt{capture_keep}) {
        truncate($cap_fh, 0);
        sysseek($cap_fh, 0, 0);
        $cap_size = 0;
    }
    syswrite($cap_fh, $chunk);
    $cap_size += $len;
}

sub match_markers {
    my ($chunk) = @_;
    return unless defined $probe_re;
    my $window = $carry . $chunk;
    my $carry_len = length $carry;
    while ($window =~ /($probe_re)/g) {
        # Only a marker that completed inside this chunk: one that ended inside the
        # carry was counted with the previous chunk (that is why the carry is at
        # least as long as a marker).
        next if pos($window) - 1 < $carry_len;
        my $v = $1;
        # The match carries its marker (`@<id>` or `K<letter>`): drop the leading
        # byte so ids stay 4 digits and letters stay one byte - the arm joins on the
        # token the typist wrote.
        $v = substr($v, 1) if $opt{strip_marker} && $v =~ /^[^0-9]/;
        printf {$echoes_fh} "%s\t%d\n", $v, $now_ms->();
        $echoes++;
    }
    $carry = length($window) > $opt{carry}
        ? substr($window, length($window) - $opt{carry})
        : $window;
}

sub flush_outgoing {
    while (@outgoing) {
        my $tok = $outgoing[0];
        # Stamp immediately before the write: the round trip is (bytes into the
        # master -> the marker out of it). Stamping before a *queued* write would
        # understate the trip by the time spent waiting for room.
        my $t = $now_ms->();
        my $n = syswrite($master, $tok);
        if (!defined $n) {
            return if $!{EAGAIN};
            # Any other error means the session is gone; drop the queue rather than
            # spin on it.
            @outgoing = ();
            return;
        }
        printf {$probes_fh} "%d\t%s\t%d\n", $probes, $tok, $t;
        $probes++;
        if ($n < length $tok) {
            $outgoing[0] = substr($tok, $n);
            return;
        }
        shift @outgoing;
    }
}

# A stdin burst: --burst BYTES written into the master once, after the launch has
# produced output. This is the 20 KB repro's shape without a second harness - the
# bytes travel the real lane (master -> launch's stdin -> the session's input path),
# the launch keeps draining its stdin so the tap never blocks, and the payload is
# free not to read any of it. The arm then scores whether the session still forwards
# output after the burst, which is the wedge's signature.
sub flush_burst {
    while (@burst) {
        my $n = syswrite($master, $burst[0]);
        if (!defined $n) {
            return if $!{EAGAIN};
            @burst = ();
            return;
        }
        $burst_written += $n;
        if ($n < length $burst[0]) {
            $burst[0] = substr($burst[0], $n);
            return;
        }
        shift @burst;
    }
    # The whole burst is in the pty's queue: stamp how long that took, which is what
    # the input lane's backpressure costs the host.
    $burst_ms = $now_ms->() - $burst_at if defined $burst_at && !defined $burst_ms;
}

sub read_probe_lane {
    my $buf;
    my $n = sysread($probe_fh, $buf, 4096);
    return unless defined $n && $n > 0;
    $pending .= $buf;
    while (length $pending >= $opt{width}) {
        push @outgoing, substr($pending, 0, $opt{width}, '');   # the arm sends one
                                                                # token per write;
                                                                # width keeps the
                                                                # framing honest
    }
    flush_outgoing();
}

sub reap_launch {
    # Kill and reap the launch. A session whose parent is gone is a stray VM with a
    # live console port, and the arm that follows would sample it.
    kill 'TERM', $child;
    for (1 .. 20) {
        my $r = waitpid($child, WNOHANG);
        return decode_status($?) if $r != 0;
        sleep 0.1;
    }
    kill 'KILL', $child;
    my $r = waitpid($child, 0);
    return $r == -1 ? undef : decode_status($?);
}

my $sel = IO::Select->new();
$sel->add($master);
$sel->add($probe_fh) if defined $probe_fh;

publish_count();
my $deadline = $opt{timeout} ? $started + $opt{timeout} : undef;

while (!$done) {
    if ($stopping || (defined $deadline && time() > $deadline)) {
        $launch_exit = reap_launch();
        $done = 1;
        last;
    }
    # Reap the launch: a payload that exits ends the session, and the harness must
    # not keep reading a master whose slave is gone.
    my $r = waitpid($child, WNOHANG);
    if ($r != 0) {
        $launch_exit = decode_status($?);
        # Drain what the pty still holds before believing the session ended.
        my ($buf, $n);
        while (defined($n = sysread($master, $buf, 65_536)) && $n > 0) {
            $bytes += $n;
            capture($buf);
            match_markers($buf);
        }
        $done = 1;
        last;
    }

    # can_read returns a *list* of handles, not an arrayref.
    my @ready = $sel->can_read(0.25);
    for my $fh (@ready) {
        if ($fh == $master) {
            my $buf;
            my $n = sysread($master, $buf, 65_536);
            if (defined $n && $n > 0) {
                $bytes += $n;
                capture($buf);
                match_markers($buf);
            } elsif (!defined $n && $!{EAGAIN}) {
                # Spurious readability: nothing there.
            } elsif (!defined $n && $!{EIO}) {
                # Every slave handle is gone: the launch ended (EIO is a pty
                # master's EOF).
                $launch_exit = reap_launch() unless defined $launch_exit;
                $done = 1;
            } else {
                $done = 1;
            }
        } elsif (defined $probe_fh && $fh == $probe_fh) {
            read_probe_lane();
        }
    }
    # Fire the burst once the session is demonstrably serving: output has arrived and
    # the wait since the tap started has passed. Chunked, so a partly-accepted burst
    # is resumable exactly like a probe.
    if (defined $opt{burst} && !$burst_fired && $bytes > 0
        && time() - $started >= ($opt{burst_after_ms} // 3000) / 1000) {
        $burst_fired = 1;
        $burst_requested = $opt{burst};
        $burst_at = $now_ms->();
        my $left = $opt{burst};
        while ($left > 0) {
            my $chunk = $left > 4096 ? 4096 : $left;
            push @burst, ('x' x $chunk);
            $left -= $chunk;
        }
        flush_burst();
    }
    flush_burst() if @burst;
    flush_outgoing() if @outgoing;
    publish_count() if time() - $last_publish >= 0.25;
}

publish_count();
close($probes_fh);
close($echoes_fh);
close($cap_fh) if defined $cap_fh;
exit 0;
