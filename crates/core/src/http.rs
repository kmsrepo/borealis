// SPDX-License-Identifier: GPL-3.0-or-later
//! Small blocking HTTP layer. API calls use [`Http::send`]; downloads stream via [`Http::agent`].
use crate::{Error, Result};
use std::time::Duration;

const MAX_API_BODY: u64 = 32 * 1024 * 1024;
/// Keeps a server that stalls in the middle of an answer from blocking the caller for good.
const API_BODY_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Http {
    agent: ureq::Agent,
}

#[derive(Debug, Default, Clone)]
pub struct Request {
    pub url: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    /// `Some` sends a POST, `None` a GET.
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Default for Http {
    fn default() -> Self {
        Self::new()
    }
}

impl Http {
    pub fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .https_only(true)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .build()
            .new_agent();
        Self { agent }
    }
    /// For streaming downloads. Non-2xx statuses are NOT errors on this agent.
    pub fn agent(&self) -> &ureq::Agent {
        &self.agent
    }
    /// Sends one request and reads the whole body; non-2xx becomes an [`Error`].
    pub fn send(&self, req: &Request) -> Result<Response> {
        self.send_within(req, API_BODY_TIMEOUT)
    }
    fn send_within(&self, req: &Request, body_timeout: Duration) -> Result<Response> {
        let limit = Some(body_timeout);
        let net = |e: ureq::Error| Error::Network(e.to_string());
        let query = req.query.iter().map(|(k, v)| (k.as_str(), v.as_str()));
        let mut res = match &req.body {
            Some(body) => {
                let mut b = self
                    .agent
                    .post(&req.url)
                    .config()
                    .timeout_recv_body(limit)
                    .build()
                    .query_pairs(query);
                for (k, v) in &req.headers {
                    b = b.header(k, v);
                }
                b.send(&body[..]).map_err(net)?
            }
            None => {
                let mut b = self
                    .agent
                    .get(&req.url)
                    .config()
                    .timeout_recv_body(limit)
                    .build()
                    .query_pairs(query);
                for (k, v) in &req.headers {
                    b = b.header(k, v);
                }
                b.call().map_err(net)?
            }
        };
        let status = res.status().as_u16();
        let body = res
            .body_mut()
            .with_config()
            .limit(MAX_API_BODY)
            .read_to_vec()
            .map_err(net)?;
        if !(200..300).contains(&status) {
            let text: String = String::from_utf8_lossy(&body).chars().take(200).collect();
            return Err(Error::from_status(status, format!("HTTP {status} {text}")));
        }
        Ok(Response { status, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn a_stalled_body_times_out() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let (finish, wait) = std::sync::mpsc::channel::<()>();
        let serving = std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            let _ = socket.read(&mut [0; 4096]);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nshort")
                .unwrap();
            let _ = wait.recv();
        });
        let http = Http {
            agent: ureq::Agent::new_with_defaults(),
        };
        let started = std::time::Instant::now();
        let answer = http.send_within(
            &Request {
                url,
                ..Default::default()
            },
            Duration::from_millis(200),
        );
        assert!(matches!(answer, Err(Error::Network(_))), "{answer:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(finish);
        serving.join().unwrap();
    }
}
