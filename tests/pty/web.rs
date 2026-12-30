//! A web server on this machine for the pictures of a page. A debug `mdd` with its address in `MDDOG_TEST_SERVER`
//! asks it for every host.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct Web {
    pub address: String,
    /// The head of each request.
    pub asked: Arc<Mutex<Vec<String>>>,
    open: Arc<AtomicBool>,
}

impl Web {
    /// Serves a `color` picture at every path. One with `late` in its path waits for `release`.
    pub fn start(color: [u8; 4]) -> Web {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let web = Web { address: listener.local_addr().unwrap().to_string(), asked: Arc::default(), open: Arc::default() };
        let (asked, open) = (web.asked.clone(), web.open.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (asked, open) = (asked.clone(), open.clone());
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let head = BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok).take_while(|l| !l.is_empty()).collect::<Vec<_>>().join("\n");
                    let path = head.split(' ').nth(1).unwrap_or_default().to_string();
                    asked.lock().unwrap().push(head);
                    while path.contains("late") && !open.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    if path.contains("slow") {
                        std::thread::sleep(Duration::from_millis(300));
                    }
                    let png = mddog::term::kitty::png(60, 40, &color.repeat(60 * 40)).unwrap();
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nCache-Control: max-age=600\r\nConnection: close\r\n\r\n", png.len());
                    let _ = stream.write_all(&png);
                });
            }
        });
        web
    }

    pub fn release(&self) {
        self.open.store(true, Ordering::SeqCst);
    }
}
