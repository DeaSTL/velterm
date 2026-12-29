//! Local `127.0.0.1` OAuth callback capture for signing in accounts on headless remote hosts
//! (Linux workstations / k8s pods) directly from a Mac/iOS client browser.

use anyhow::{Context, Result, bail};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const MAX_REQUEST_LINE_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedOAuthCallback {
    pub code: String,
    pub state: Option<String>,
}

/// Binds an ephemeral local HTTP callback listener (`http://127.0.0.1:<port>/callback`) and
/// returns `(redirect_uri, listener)` ready to accept a single OAuth redirect.
pub async fn bind_local_callback(port: u16) -> Result<(String, TcpListener)> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .context("bind local OAuth callback listener")?;
    let actual_port = listener.local_addr()?.port();
    Ok((
        format!("http://127.0.0.1:{actual_port}/callback"),
        listener,
    ))
}

/// Waits up to `timeout` for the browser redirect on `listener`, extracts `?code=...&state=...`,
/// and responds with a crisp confirmation page.
pub async fn wait_for_callback(
    listener: TcpListener,
    timeout: Duration,
) -> Result<CapturedOAuthCallback> {
    let (mut stream, _) = tokio::time::timeout(timeout, listener.accept())
        .await
        .context("timed out waiting for OAuth browser callback")??;

    let mut reader = BufReader::new(&mut stream);
    let request_line = read_bounded_line(&mut reader, MAX_REQUEST_LINE_BYTES).await?;

    let target = request_line.split_whitespace().nth(1).unwrap_or("");
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
    let mut code = None;
    let mut state = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "code" {
                code = Some(percent_decode(v));
            } else if k == "state" {
                state = Some(percent_decode(v));
            }
        }
    }

    let html = "<!doctype html><html><body style=\"font-family:system-ui;background:#0a0a0b;color:#f4f3ef;padding:40px\"><h2>Velterm OAuth Complete</h2><p>Credentials forwarded securely over mTLS. You may close this tab.</p></body></html>";
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        html.len(),
        html
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;

    let Some(code) = code else {
        bail!("OAuth callback missing `code` query parameter");
    };
    Ok(CapturedOAuthCallback { code, state })
}

async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<String> {
    let mut buf = Vec::with_capacity(256);
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            break;
        }
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            let take = (nl + 1).min(max_bytes.saturating_sub(buf.len()));
            buf.extend_from_slice(&avail[..take]);
            reader.consume(nl + 1);
            break;
        }
        let n = avail.len();
        let take = n.min(max_bytes.saturating_sub(buf.len()));
        buf.extend_from_slice(&avail[..take]);
        reader.consume(n);
        if buf.len() >= max_bytes {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream;

    #[tokio::test]
    async fn captures_oauth_code_and_state_from_local_browser_redirect() {
        let (uri, listener) = bind_local_callback(0).await.unwrap();
        let port: u16 = uri
            .trim_start_matches("http://127.0.0.1:")
            .trim_end_matches("/callback")
            .parse()
            .unwrap();

        let client = tokio::spawn(async move {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(b"GET /callback?code=abc%20123&state=xyz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .await
                .unwrap();
        });

        let cb = wait_for_callback(listener, Duration::from_secs(2)).await.unwrap();
        client.await.unwrap();
        assert_eq!(cb.code, "abc 123");
        assert_eq!(cb.state.as_deref(), Some("xyz"));
    }
}
