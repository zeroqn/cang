# 04 - the client's initial size: already a frame, now applied before Attach

`cang attach` writes the terminal's size as `Frame::Resize` **immediately before**
`Frame::Attach` (`crates/cang/src/runtime/session/attach.rs:495-510`), and again on
every live change (`:537`). So the port arm does not need a second size channel:
it needs the pump to *apply* a `Resize` that arrives before `Attach`.

That is what `port_post_start_handshake` does - `set_winsize` on the PTY plus
`terminal_state.resize`, then keep waiting for `Attach`. Measured VM-free
(`cang-guest-init` test `a_resize_before_attach_reaches_the_pty_and_the_session_starts_attached`):
the frames `Resize{40,120}` then `Attach` arrive in one write, the handshake
returns "attached", and the terminal state is 120 columns.

What the earlier live arm's `24 80` meant: the pump starts with the default window
because **no client had attached yet** (the arm's `cang` had `stdin=/dev/null`, so
it had no terminal size to send). A client with a terminal sends its own size
before `Attach`, so the default is only the pre-attach window.

Remaining gap, and it is the same one [06](06-host-listener-and-relay.md) already
records: a **live** end-to-end run with a real terminal, which needs a TTY the
arm harness does not have.

