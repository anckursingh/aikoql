//! The spawned-server helpers themselves (tests/common). A flake in admin_api / rbac_rest failed with "health: " (an
//! empty reply) or "server never served /health": the port came from bind(:0), the OS ephemeral range, so before the
//! server bound it any client connection could take it as its local port (the server then failed to bind), and a
//! health probe to a port nobody listens on can connect to itself and read nothing.

mod common;

use std::io::{Read, Write};
use std::time::{Duration, Instant};

#[test]
fn a_server_port_is_below_every_os_ephemeral_range() {
    for _ in 0..50 {
        let p = common::free_port();
        assert!(p < 32_768, "port {p} is in an ephemeral range: a client connection can take it before the server binds it");
    }
}

#[test]
fn wait_health_waits_past_an_empty_reply_for_a_real_http_answer() {
    let port = common::free_port();
    let l = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    std::thread::spawn(move || {
        // the first two connections close without a word (a self-connect reads the same nothing), then it answers
        for (n, c) in l.incoming().flatten().enumerate() {
            let mut c = c;
            if n < 2 {
                continue;
            }
            let mut buf = [0u8; 512];
            let _ = c.read(&mut buf);
            let _ =
                c.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
        }
    });
    let got = common::wait_health(port, Instant::now() + Duration::from_secs(10));
    assert!(
        got.starts_with("HTTP/1.1 200"),
        "wait_health returned {got:?}"
    );
}
