use super::*;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::thread;

fn serve(response: impl FnOnce(TcpStream) + Send + 'static) -> (ResolvedAttachment, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let att = direct_url_attachment(&format!("http://{}/sample.zip", listener.local_addr().unwrap()));
    let server = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        for line in BufReader::new(&socket).lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        response(socket);
    });
    (att, server)
}

fn download(
    att: &ResolvedAttachment,
    out: Option<&str>,
    max_bytes: u64,
    dry_run: bool,
    timeout: Duration,
) -> Result<Value, FetchError> {
    download_attachment(
        att,
        FetchOptions {
            out,
            max_bytes,
            dry_run,
            ..Default::default()
        },
        timeout,
    )
}

fn progressing_download(timeout: Duration, interval: Duration) {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("result.zip");
    let size = CHUNK_SIZE * 2;
    let (att, server) = serve(move |mut socket| {
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n").unwrap();
        for i in 0..8 {
            if i > 0 {
                thread::sleep(interval);
            }
            socket.write_all(&[i; CHUNK_SIZE / 4]).unwrap();
        }
    });
    assert!(interval * 7 > timeout);
    let result = download(&att, dest.to_str(), size as u64, false, timeout).unwrap();
    server.join().unwrap();
    assert_eq!(result["sizeBytes"], size);
    let expected: Vec<u8> = (0..8).flat_map(|i| std::iter::repeat_n(i, CHUNK_SIZE / 4)).collect();
    assert_eq!(fs::read(&dest).unwrap(), expected);
    assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn follows_four_file_redirects_but_never_downloads_a_sign_in_page() {
    for login in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("result.zip");
        fs::write(&dest, b"existing").unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let att = direct_url_attachment(&format!("http://{}/0", server.server_addr()));
        let worker = thread::spawn(move || {
            for hop in 0..=4 {
                let req = server.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
                assert_eq!(req.url(), format!("/{hop}"));
                if hop == 4 {
                    req.respond(tiny_http::Response::from_data(b"file".to_vec())).unwrap();
                    break;
                }
                let location = if hop == 3 && login {
                    "https://login.microsoftonline.com/tenant?private=value".to_string()
                } else {
                    format!("/{}", hop + 1)
                };
                let header = tiny_http::Header::from_bytes("Location", location).unwrap();
                req.respond(tiny_http::Response::empty(302).with_header(header))
                    .unwrap();
                if login && hop == 3 {
                    break;
                }
            }
        });
        let result = download(&att, dest.to_str(), 0, false, Duration::from_secs(3));
        worker.join().unwrap();
        if login {
            let err = result.unwrap_err();
            assert!(err.0.contains("Microsoft sign-in") && !err.0.contains("expired") && !err.0.contains("private"));
            assert_eq!(fs::read(&dest).unwrap(), b"existing");
        } else {
            assert_eq!(result.unwrap()["sizeBytes"], 4);
            assert_eq!(fs::read(&dest).unwrap(), b"file");
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn dry_run_retries_head_login_once_with_get_and_checks_html() {
    for login in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("result.zip");
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let att = direct_url_attachment(&format!("http://{}/file", server.server_addr()));
        let worker = thread::spawn(move || {
            let req = server.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
            assert_eq!(req.method(), &tiny_http::Method::Head);
            let header = tiny_http::Header::from_bytes("Location", "https://login.microsoftonline.com/").unwrap();
            req.respond(tiny_http::Response::empty(302).with_header(header))
                .unwrap();
            let req = server.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
            assert_eq!(req.method(), &tiny_http::Method::Get);
            assert_eq!(req.url(), "/file");
            if login {
                let ct = tiny_http::Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap();
                req.respond(tiny_http::Response::from_string("<html>Sign in to your account</html>").with_header(ct))
                    .unwrap();
            } else {
                req.respond(tiny_http::Response::from_data(b"file".to_vec())).unwrap();
            }
        });
        let result = download(&att, dest.to_str(), 0, true, Duration::from_secs(3));
        worker.join().unwrap();
        if login {
            assert!(result.unwrap_err().0.contains("Microsoft login page"));
        } else {
            assert_eq!(result.unwrap()["sizeBytes"], 4);
        }
        assert!(!dest.exists());
    }
}

#[test]
fn metadata_size_mismatch_cannot_replace_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("result.zip");
    fs::write(&dest, b"existing").unwrap();
    let (att, worker) = serve(|mut socket| {
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc").unwrap();
    });
    let opts = FetchOptions {
        out: dest.to_str(),
        ..Default::default()
    };
    let error = transfer(&att, opts, Duration::from_secs(3), att.url.clone(), &[], Some(5))
        .unwrap_err()
        .into_fetch_error();
    worker.join().unwrap();
    assert!(error.0.contains("Graph reported 5 bytes"));
    assert_eq!(fs::read(&dest).unwrap(), b"existing");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn download_timeout_restarts_on_progress() {
    progressing_download(Duration::from_millis(500), Duration::from_millis(110));
}

#[test]
#[ignore = "runs for 70 seconds to exercise the production timeout"]
fn download_can_exceed_sixty_seconds() {
    progressing_download(transport::READ_TIMEOUT, Duration::from_secs(10));
}

#[test]
fn stalled_download_reports_progress_and_preserves_destination() {
    for received in [13, CHUNK_SIZE + 13] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("result.zip");
        fs::write(&dest, b"existing").unwrap();
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let (att, server) = serve(move |mut socket| {
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n").unwrap();
            socket.write_all(&vec![1; received]).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(5));
        });
        let err = download(
            &att,
            dest.to_str(),
            DEFAULT_MAX_BYTES,
            false,
            Duration::from_millis(500),
        )
        .unwrap_err();
        drop(done);
        server.join().unwrap();
        assert!(err.0.contains("timeout: no network data"), "{err}");
        assert!(err.0.contains(&format!("{received} of 100000 bytes")), "{err}");
        assert!(err.0.contains("retry"), "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"existing");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn large_downloads_are_unlimited_unless_a_cap_is_requested() {
    check_download_size(5_368_709_120, DEFAULT_MAX_BYTES).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("result.zip");
    for dry_run in [true, false] {
        let (att, server) = serve(|mut socket| {
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 5368709120\r\n\r\n").unwrap();
        });
        let result = download(&att, dest.to_str(), 2_147_483_648, dry_run, transport::READ_TIMEOUT);
        server.join().unwrap();
        if dry_run {
            assert_eq!(result.unwrap()["sizeBytes"], 5_368_709_120_u64);
        } else {
            let err = result.unwrap_err();
            assert!(err.0.contains("limit of 2147483648 bytes"), "{err}");
            assert!(err.0.contains("--max-bytes 5368709120"), "{err}");
        }
        assert!(!dest.exists());
    }
}

#[test]
fn unknown_size_still_enforces_limit_during_streaming() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("result.zip");
    let (att, server) = serve(|mut socket| {
        write!(socket, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").unwrap();
        socket.write_all(&[1; CHUNK_SIZE + 1]).unwrap();
    });
    let err = download(&att, dest.to_str(), CHUNK_SIZE as u64, false, transport::READ_TIMEOUT).unwrap_err();
    server.join().unwrap();
    assert!(err.0.contains("limit of 65536 bytes"), "{err}");
    assert!(err.0.contains("65537 bytes"), "{err}");
    assert!(err.0.contains("--max-bytes"), "{err}");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn dry_run_does_not_create_output_directories() {
    let dir = tempfile::tempdir().unwrap();
    let nested_dir = dir.path().join("does-not-exist-yet");
    let dest = nested_dir.join("result.zip");
    let (att, server) = serve(|mut socket| {
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 42\r\n\r\n").unwrap();
    });
    let res = download(&att, dest.to_str(), DEFAULT_MAX_BYTES, true, transport::READ_TIMEOUT).unwrap();
    server.join().unwrap();
    assert_eq!(res["dryRun"], true);
    assert!(!nested_dir.exists(), "dry-run must not create parent directories");
}
