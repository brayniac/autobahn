//! A TCP forwarder in front of a test server that can be stopped and
//! started again on the same port. Stopped, it refuses connections and has
//! closed every connection it was forwarding, as a server that has exited
//! does. A restart can forward to another upstream, a new server process
//! over the same database.

use std::net::SocketAddr;
use std::sync::Mutex;

use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

pub struct Proxy {
    addr: SocketAddr,
    upstream: Mutex<SocketAddr>,
    task: Mutex<Option<JoinHandle<()>>>,
    /// Bound to `addr` without listening while the proxy is stopped. A
    /// connection is still refused (no listening socket), but the port
    /// cannot go to a concurrent test's `bind("127.0.0.1:0")`, whose server
    /// would answer a retried call with a 401 for the foreign token
    /// (AB-3773). Linux only: macOS drops a SYN to a bound, non-listening
    /// socket instead of refusing it, so there the port stays free and the
    /// flake stays possible.
    holder: Mutex<Option<TcpSocket>>,
}

impl Proxy {
    /// A running proxy to `upstream` (`http://127.0.0.1:N`).
    pub async fn start(upstream: &str) -> Proxy {
        let upstream = parse(upstream);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let p = Proxy {
            addr,
            upstream: Mutex::new(upstream),
            task: Mutex::new(None),
            holder: Mutex::new(None),
        };
        p.serve(listener);
        p
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn serve(&self, listener: TcpListener) {
        let upstream = *self.upstream.lock().unwrap();
        let task = tokio::spawn(async move {
            // Dropped with this task, which aborts every forwarding task and
            // closes its sockets.
            let mut conns = JoinSet::new();
            loop {
                let Ok((mut down, _)) = listener.accept().await else {
                    continue;
                };
                conns.spawn(async move {
                    if let Ok(mut up) = TcpStream::connect(upstream).await {
                        let _ = tokio::io::copy_bidirectional(&mut down, &mut up).await;
                    }
                });
            }
        });
        *self.task.lock().unwrap() = Some(task);
    }

    /// Close the listener and every forwarded connection, and hold the port.
    pub async fn stop(&self) {
        let task = self.task.lock().unwrap().take();
        if let Some(t) = task {
            t.abort();
            let _ = t.await;
        }
        // Linux only: macOS drops a SYN to a bound, non-listening socket
        // instead of refusing it, so there the port is left free (AB-3773).
        if cfg!(not(target_os = "linux")) {
            return;
        }
        let mut tries = 0;
        let sock = loop {
            let s = TcpSocket::new_v4().unwrap();
            // Closed forwarded connections can leave the port's address
            // pairs in TIME_WAIT.
            s.set_reuseaddr(true).unwrap();
            match s.bind(self.addr) {
                Ok(()) => break s,
                Err(e) => {
                    tries += 1;
                    assert!(tries < 100, "holding {}: {e}", self.addr);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        };
        *self.holder.lock().unwrap() = Some(sock);
    }

    /// Listen on the same port again, forwarding to `upstream`
    /// (`http://127.0.0.1:N`) from now on. Call it while stopped.
    #[allow(dead_code)]
    pub async fn restart_to(&self, upstream: &str) {
        *self.upstream.lock().unwrap() = parse(upstream);
        self.restart().await;
    }

    /// Listen on the same port again.
    pub async fn restart(&self) {
        let held = self.holder.lock().unwrap().take();
        if let Some(sock) = held {
            self.serve(sock.listen(1024).unwrap());
            return;
        }
        let mut tries = 0;
        let listener = loop {
            match TcpListener::bind(self.addr).await {
                Ok(l) => break l,
                Err(e) => {
                    tries += 1;
                    assert!(tries < 100, "rebinding {}: {e}", self.addr);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        };
        self.serve(listener);
    }
}

fn parse(upstream: &str) -> SocketAddr {
    upstream
        .trim_start_matches("http://")
        .parse()
        .expect("upstream address")
}
