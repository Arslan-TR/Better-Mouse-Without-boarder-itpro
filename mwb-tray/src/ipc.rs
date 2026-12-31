//! Connection to the service, reconnects if the service restarts.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use lan_mouse_ipc::{FrontendEvent, FrontendRequest, FrontendRequestWriter};

pub enum Message {
    Event(FrontendEvent),
    Disconnected,
}

#[derive(Clone)]
pub struct Ipc {
    writer: Arc<Mutex<Option<FrontendRequestWriter>>>,
    #[cfg(test)]
    pub sent: Arc<Mutex<Vec<FrontendRequest>>>,
}

impl Ipc {
    /// `handler` is called on another thread.
    pub fn start(mut handler: impl FnMut(Message) + Send + 'static) -> Self {
        let writer = Arc::new(Mutex::new(None));
        let shared = writer.clone();
        thread::spawn(move || loop {
            let (mut reader, tx) = match lan_mouse_ipc::connect() {
                Ok(connection) => connection,
                Err(e) => {
                    log::warn!("could not connect to the service: {e}");
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            *shared.lock().unwrap() = Some(tx);
            while let Some(event) = reader.next_event() {
                match event {
                    Ok(event) => handler(Message::Event(event)),
                    Err(lan_mouse_ipc::IpcError::Json(e)) => log::warn!("unknown event: {e}"),
                    Err(_) => break,
                }
            }
            *shared.lock().unwrap() = None;
            handler(Message::Disconnected);
        });
        Self {
            writer,
            #[cfg(test)]
            sent: Arc::default(),
        }
    }

    /// Not connected to a service, collects what is sent.
    #[cfg(test)]
    pub fn fake() -> Self {
        Self {
            writer: Arc::default(),
            sent: Arc::default(),
        }
    }

    pub fn send(&self, request: FrontendRequest) {
        #[cfg(test)]
        self.sent.lock().unwrap().push(request.clone());
        if let Some(writer) = self.writer.lock().unwrap().as_mut() {
            if let Err(e) = writer.request(request) {
                log::warn!("request failed: {e}");
            }
        }
    }
}
