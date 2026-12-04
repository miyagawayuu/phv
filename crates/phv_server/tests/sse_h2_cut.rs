//! Ending an event stream that holds too much ends that stream only, not the
//! HTTP/2 connection it shares with other requests (found by the 22nd
//! assessment, A-5: a reverse proxy carries many visitors over one connection,
//! and one visitor who never read their stream had every other visitor's
//! request on that connection dropped with it).

use http_body_util::{BodyExt, Empty};
use hyper_util::rt::{TokioExecutor, TokioIo};
use phv_server::{serve_on, ServeOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

fn write(dir: &Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn get(addr: SocketAddr, path: &str) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

fn request(addr: SocketAddr, path: &str, sse: bool) -> hyper::Request<Empty<bytes::Bytes>> {
    let mut b = hyper::Request::builder().uri(format!("http://localhost:{}{path}", addr.port()));
    if sse {
        b = b.header("accept", "text/event-stream");
    }
    b.body(Empty::<bytes::Bytes>::new()).unwrap()
}

#[test]
fn an_unread_stream_is_ended_without_the_connection() {
    let dir = std::env::temp_dir().join(format!("phv-sse-h2-cut-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    write(&dir, "phv.toml", "[server]\nh2c = true\n");
    write(
        &dir,
        "public/chat.ws.phv",
        "<?phv\nimport std.ws.{socket, WsEvent};\n$ws = socket();\nif ($ws->event == WsEvent::Open) {\n    $ws->join(\"news\");\n    $ws->send(\"hi\");\n}\n",
    );
    write(
        &dir,
        "public/pub.phv",
        "<?phv\nimport std.ws.publish;\npublish(\"news\", str_repeat(\"x\", 900000));\necho \"sent\";\n",
    );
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
        // The stream's window stays at 64 KB as its body is never read; the
        // connection's is large enough for everything published.
        let (mut send, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .initial_stream_window_size(65_535)
            .initial_connection_window_size(64 << 20)
            .handshake(TokioIo::new(tcp))
            .await
            .unwrap();
        tokio::spawn(conn);
        let mut events = send.send_request(request(addr, "/chat", true)).await.unwrap().into_body();
        let first = tokio::time::timeout(Duration::from_secs(30), events.frame()).await.expect("an event");
        assert!(first.is_some(), "the event stream ended at once");
        // Another visitor's page on the same connection, then 2.7 MB of
        // events for the stream that is not read.
        let slow = tokio::spawn(send.send_request(request(addr, "/slow", false)));
        tokio::time::sleep(Duration::from_millis(300)).await;
        for _ in 0..3 {
            let r = tokio::task::spawn_blocking(move || get(addr, "/pub")).await.unwrap();
            assert!(r.ends_with("sent"), "{r}");
        }
        let resp = tokio::time::timeout(Duration::from_secs(30), slow)
            .await
            .expect("the other page was answered")
            .unwrap()
            .expect("the other page's request was not dropped with the connection");
        assert_eq!(resp.status(), 200);
        let body = resp.into_body().collect().await.expect("the whole page").to_bytes();
        assert_eq!(&body[..], b"done");
        // The unread stream was ended: reading it now comes to an end well
        // before the 2.7 MB published.
        let mut read = 0usize;
        while let Some(Ok(f)) =
            tokio::time::timeout(Duration::from_secs(30), events.frame()).await.expect("the stream ends")
        {
            read += f.into_data().map(|d| d.len()).unwrap_or(0);
        }
        assert!(read < 3 * 900_000, "the unread stream got all {read} bytes: it was not ended");
    });
    let _ = std::fs::remove_dir_all(&dir);
}
