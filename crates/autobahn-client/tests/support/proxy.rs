//! A TCP forwarder in front of a test server that can be stopped and
//! started again on the same port. Stopped, it refuses connections and has
//! closed every connection it was forwarding, as a server that has exited
//! does. A restart can forward to another upstream, a new server process
//! over the same database.

use std::net::SocketAddr;
use std::sync::Mutex;

use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

pub struct Proxy {
    addr: SocketAddr,
    upstream: Mutex<SocketAddr>,
    task: Mutex<Option<JoinHandle<()>>>,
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

    /// Close the listener and every forwarded connection.
    pub async fn stop(&self) {
        let task = self.task.lock().unwrap().take();
        if let Some(t) = task {
            t.abort();
            let _ = t.await;
        }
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
