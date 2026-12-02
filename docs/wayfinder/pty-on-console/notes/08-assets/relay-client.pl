#!/usr/bin/perl
# Minimal attach-protocol client for the console-port relay arm
# (map `pty-on-console`, ticket 06). Writes frames to the worker's
# `pty-port.sock` and decodes what the pump sends back.
use strict; use warnings;
use IO::Socket::UNIX;

my $path = $ARGV[0] or die "usage: relay-client.pl <socket>\n";
my $sock = IO::Socket::UNIX->new(Type => SOCK_STREAM, Peer => $path)
  or die "connect $path: $!\n";
binmode $sock;

sub send_frame {
  my ($tag, $payload) = @_;
  my $len = length $payload;
  print $sock pack('C N', $tag, $len), $payload;
}
sub frames {
  my ($want, $deadline) = @_;
  my $out = '';
  while (time < $deadline) {
    my $buf;
    my $n = sysread($sock, $buf, 4096);
    if (defined $n && $n > 0) { $out .= $buf; }
    else { last if defined $n && $n == 0; select(undef, undef, undef, 0.05); }
    last if length $out >= $want;
  }
  return $out;
}

my $hello = frames(3, time + 15);
die "no Hello greeting\n" unless length $hello >= 7;
substr($hello, 0, 7, '');
print "HELLO ok\n";
send_frame(2, '');                    # Attach
send_frame(3, "stty size\r");         # Data
my $first = $hello . frames(20, time + 10);
print "SIZE1: ", ($first =~ /(\d+ \d+)/ ? $1 : '(none)'), "\n";
send_frame(4, pack('n n', 40, 120));  # Resize 40x120
send_frame(3, "stty size\r");
my $second = frames(20, time + 10);
print "SIZE2: ", ($second =~ /(\d+ \d+)/ ? $1 : '(none)'), "\n";
send_frame(3, "exit\r");
my $third = frames(40, time + 10);
print "EXIT_FRAME: ", ($third =~ /\x06/s ? 'yes' : 'no'), "\n";
close $sock;
exit 0;

