//! A stream given no window does not take the HTTP/2 connection's other
//! requests with it when the connection is closed for it (found by the
//! re-attack of the 22nd assessment's fixes: behind a reverse proxy, a response
//! one visitor never read made the server drop the proxy's connection after
//! the write stall, with every request in flight on it).

use http_body_util::{BodyExt, Empty};
use hyper_util::rt::{TokioExecutor, TokioIo};
use phv_server::{serve_on, set_h2_stall_for_tests, ServeOptions};
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

fn write(dir: &Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn request(addr: SocketAddr, path: &str) -> hyper::Request<Empty<bytes::Bytes>> {
    hyper::Request::builder()
        .uri(format!("http://localhost:{}{path}", addr.port()))
        .body(Empty::<bytes::Bytes>::new())
        .unwrap()
}

#[test]
fn a_stalled_stream_lets_the_other_requests_finish() {
    set_h2_stall_for_tests(Duration::from_secs(2));
    let dir = std::env::temp_dir().join(format!("phv-h2-stall-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write(&dir, "phv.toml", "[server]\nh2c = true\n");
    write(&dir, "public/big.phv", "<?phv\necho str_repeat(\"x\", 1000000);\n");
    write(
        &dir,
        "public/slow.phv",
        "<?phv\n$t = microtime();\n$n = 0;\nwhile (microtime() - $t < 2.0) { $n = $n + 1; }\necho \"done\";\n",
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let opts = ServeOptions {
        root: dir.clone(),
        host: "127.0.0.1".into(),
        port: 0,
        dev: false,
        time_limit: Duration::from_secs(10),
        watch: false,
    };
    std::thread::spawn(move || serve_on(listener, opts).unwrap());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut send, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .initial_stream_window_size(65_535)
            .initial_connection_window_size(64 << 20)
            .handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        tokio::spawn(conn);
        // A large page whose body is never read: its stream's window stays shut.
        let big = send.send_request(request(addr, "/big")).await.unwrap();
        assert_eq!(big.status(), 200);
        // Another visitor's page, started just before the stall is found.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let slow = tokio::spawn(send.send_request(request(addr, "/slow")));
        let resp = tokio::time::timeout(Duration::from_secs(20), slow)
            .await
            .expect("the other page was answered")
            .unwrap()
            .expect("the other page's request was not dropped with the connection");
        assert_eq!(resp.status(), 200);
        let body = resp.into_body().collect().await.expect("the whole page").to_bytes();
        assert_eq!(&body[..], b"done");
        drop(big);
    });
    let _ = std::fs::remove_dir_all(&dir);
}
