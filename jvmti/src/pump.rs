//! Shared streaming pump: drain a producer's buffer to the client socket
//! while watching for a stop token or disconnect, and emit a MEM status line
//! about once a second. Used by PROBE_STREAM (alloc.rs keeps its own older
//! copy of this loop).
//!
//! The mid-stream read is non-blocking on purpose: a blocking read here once
//! parked the listener thread forever after a poll wake-up with no usable
//! data. The pump must never be able to block indefinitely on the client.

use std::os::raw::c_int;

/// Runs until the stop token arrives or the client disappears. `drain` is
/// called every ~100 ms and must return None when the client is gone.
/// Returns true if the client went away.
pub fn run(fd: c_int, stop_token: &[u8], mut drain: impl FnMut(c_int) -> Option<()>) -> bool {
    let mut client_gone = false;
    let mut stop_requested = false;
    let mut ticks: u32 = 0;
    let mut cmd_buf: Vec<u8> = Vec::new();
    if !crate::alloc::send_mem_line(fd) {
        return true;
    }
    while !client_gone && !stop_requested {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let pr = unsafe { libc::poll(&mut pfd, 1, 100) };
        if pr > 0 {
            if pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                client_gone = true;
                break;
            }
            if pfd.revents & libc::POLLIN != 0 {
                let mut buf = [0u8; 256];
                let n = unsafe {
                    libc::recv(
                        fd,
                        buf.as_mut_ptr() as *mut std::os::raw::c_void,
                        buf.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if n == 0 {
                    client_gone = true;
                    break;
                }
                if n > 0 {
                    cmd_buf.extend_from_slice(&buf[..n as usize]);
                    if cmd_buf.windows(stop_token.len()).any(|w| w == stop_token) {
                        stop_requested = true;
                    }
                    if cmd_buf.len() > 4096 {
                        cmd_buf.clear();
                    }
                }
            }
        }
        if drain(fd).is_none() {
            client_gone = true;
            break;
        }
        ticks += 1;
        if ticks % 10 == 0 && !crate::alloc::send_mem_line(fd) {
            client_gone = true;
        }
    }
    client_gone
}
