#[macro_use]
extern crate log;

use std::time::Duration;

use futures::future::join_all;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{TcpListener, TcpStream};
#[cfg(unix)]
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

/// Max time to wait for the modbus device to connect/respond before giving
/// up and treating the connection as dead. Without this, an unresponsive
/// device wedges the whole device-actor task forever, which in turn leaves
/// every client task (and its socket) stuck and unable to notice the peer
/// has closed the connection -> sockets pile up in CLOSE_WAIT.
const DEVICE_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Max time a client request is allowed to wait for a reply from the
/// device actor (queueing time + device round trip). Prevents a stalled
/// device from blocking client tasks (and their sockets) indefinitely.
const CLIENT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

// Use Jemalloc only for musl-64 bits platforms
//#[cfg(all(target_env = "musl", target_pointer_width = "64"))]
//#[global_allocator]
//static ALLOC: jemallocator::Jemalloc = jemallocator::Jemalloc;

type Frame = Vec<u8>;
type ReplySender = oneshot::Sender<Frame>;

#[derive(Debug)]
enum Message {
    Connection,
    Disconnection,
    Packet(Frame, ReplySender),
}

type ChannelRx = mpsc::Receiver<Message>;
type ChannelTx = mpsc::Sender<Message>;

type Error = Box<dyn std::error::Error + Send + Sync + 'static>;
type Result<T> = std::result::Result<T, Error>;

type TcpReader = BufReader<tokio::net::tcp::OwnedReadHalf>;
type TcpWriter = BufWriter<tokio::net::tcp::OwnedWriteHalf>;

/// Run `fut` but fail with an error instead of hanging forever if it
/// doesn't complete within `duration`. This is what lets callers treat a
/// stall (e.g. an unresponsive modbus device) as an ordinary I/O error,
/// which in turn drops the stream and closes the socket instead of
/// leaving the owning task (and its fd) parked forever.
async fn with_timeout<T>(duration: Duration, fut: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    match timeout(duration, fut).await {
        Ok(result) => result,
        Err(_) => Err(format!("timed out after {:?}", duration).into()),
    }
}

fn frame_size(frame: &[u8]) -> Result<usize> {
    Ok(u16::from_be_bytes(frame[4..6].try_into()?) as usize)
}

fn split_connection(stream: TcpStream) -> (TcpReader, TcpWriter) {
    let (reader, writer) = stream.into_split();
    (BufReader::new(reader), BufWriter::new(writer))
}

async fn create_connection(url: &str) -> Result<(TcpReader, TcpWriter)> {
    let stream = with_timeout(DEVICE_IO_TIMEOUT, async {
        Ok(TcpStream::connect(url).await?)
    })
    .await?;
    stream.set_nodelay(true)?;
    Ok(split_connection(stream))
}

async fn read_frame(stream: &mut TcpReader) -> Result<Frame> {
    let mut buf = vec![0u8; 6];
    // Read header
    stream.read_exact(&mut buf).await?;
    // calculate payload size
    let total_size = 6 + frame_size(&buf)?;
    buf.resize(total_size, 0);
    stream.read_exact(&mut buf[6..total_size]).await?;
    Ok(buf)
}

#[derive(Debug, Deserialize)]
struct Listen {
    bind: String,
}

#[derive(Debug, Deserialize)]
struct Modbus {
    url: String,
}

struct Device {
    url: String,
    stream: Option<(TcpReader, TcpWriter)>,
}

impl Device {
    pub fn new(url: &str) -> Device {
        Device {
            url: url.to_string(),
            stream: None,
        }
    }

    async fn connect(&mut self) -> Result<()> {
        match create_connection(&self.url).await {
            Ok(connection) => {
                info!("modbus connection to {} sucessfull", self.url);
                self.stream = Some(connection);
                Ok(())
            }
            Err(error) => {
                self.stream = None;
                info!("modbus connection to {} error: {} ", self.url, error);
                Err(error)
            }
        }
    }

    fn disconnect(&mut self) {
        self.stream = None;
    }

    fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    async fn raw_write_read(&mut self, frame: &Frame) -> Result<Frame> {
        let (reader, writer) = self.stream.as_mut().ok_or("no modbus connection")?;
        with_timeout(DEVICE_IO_TIMEOUT, async {
            writer.write_all(&frame).await?;
            writer.flush().await?;
            Ok(())
        })
        .await?;
        with_timeout(DEVICE_IO_TIMEOUT, read_frame(reader)).await
    }

    async fn write_read(&mut self, frame: &Frame) -> Result<Frame> {
        if self.is_connected() {
            let result = self.raw_write_read(&frame).await;
            match result {
                Ok(reply) => Ok(reply),
                Err(error) => {
                    warn!("modbus error: {}. Retrying...", error);
                    self.connect().await?;
                    self.raw_write_read(&frame).await
                }
            }
        } else {
            self.connect().await?;
            self.raw_write_read(&frame).await
        }
    }

    async fn handle_packet(&mut self, frame: Frame, channel: ReplySender) -> Result<()> {
        info!("modbus request {}: {} bytes", self.url, frame.len());
        debug!("modbus request {}: {:?}", self.url, &frame[..]);
        let reply = self.write_read(&frame).await?;
        info!("modbus reply {}: {} bytes", self.url, reply.len());
        debug!("modbus reply {}: {:?}", self.url, &reply[..]);
        channel
            .send(reply)
            .or_else(|error| Err(format!("error sending reply to client: {:?}", error).into()))
    }

    async fn run(&mut self, channel: &mut ChannelRx) {
        let mut nb_clients = 0;

        while let Some(message) = channel.recv().await {
            match message {
                Message::Connection => {
                    nb_clients += 1;
                    info!("new client connection (active = {})", nb_clients);
                }
                Message::Disconnection => {
                    nb_clients -= 1;
                    info!("client disconnection (active = {})", nb_clients);
                    if nb_clients == 0 {
                        info!("disconnecting from modbus at {} (no clients)", self.url);
                        self.disconnect();
                    }
                }
                Message::Packet(frame, channel) => {
                    if let Err(_) = self.handle_packet(frame, channel).await {
                        self.disconnect();
                    }
                }
            }
        }
    }

    async fn launch(url: &str, channel: &mut ChannelRx) {
        let mut modbus = Self::new(url);
        modbus.run(channel).await;
    }
}

#[derive(Debug, Deserialize)]
struct Bridge {
    listen: Listen,
    modbus: Modbus,
}

impl Bridge {
    pub async fn run(&mut self) {
        let listener = TcpListener::bind(&self.listen.bind).await.unwrap();
        let modbus_url = self.modbus.url.clone();
        let (tx, mut rx) = mpsc::channel::<Message>(32);
        tokio::spawn(async move {
            Device::launch(&modbus_url, &mut rx).await;
        });
        info!(
            "Ready to accept requests on {} to {}",
            &self.listen.bind, &self.modbus.url
        );
        loop {
            let (client, _) = listener.accept().await.unwrap();
            let tx = tx.clone();
            tokio::spawn(async move {
                if let Err(err) = Self::handle_client(client, tx).await {
                    error!("Client error: {:?}", err);
                }
            });
        }
    }

    async fn handle_client(client: TcpStream, channel: ChannelTx) -> Result<()> {
        client.set_nodelay(true)?;
        timeout(CLIENT_REQUEST_TIMEOUT, channel.send(Message::Connection)).await??;

        let result = Self::client_loop(client, &channel).await;

        // Best-effort: by this point client_loop has already dropped its
        // half of the socket, so a stall here can no longer cause
        // CLOSE_WAIT, but we still bound it so the task itself doesn't
        // leak forever if the device actor is wedged.
        let _ = timeout(
            CLIENT_REQUEST_TIMEOUT,
            channel.send(Message::Disconnection),
        )
        .await;

        result
    }

    async fn client_loop(client: TcpStream, channel: &ChannelTx) -> Result<()> {
        let (mut reader, mut writer) = split_connection(client);
        while let Ok(buf) = read_frame(&mut reader).await {
            let (tx, rx) = oneshot::channel();
            // Bounded send: if the device actor's queue is full (e.g. it's
            // wedged talking to an unresponsive device) this errors out
            // instead of blocking forever, so the loop exits and the
            // socket gets dropped/closed below.
            timeout(CLIENT_REQUEST_TIMEOUT, channel.send(Message::Packet(buf, tx))).await??;
            // Bounded reply wait: same reasoning - a device that never
            // answers must not be able to wedge this client's socket open
            // indefinitely.
            let reply = timeout(CLIENT_REQUEST_TIMEOUT, rx).await??;
            writer.write_all(&reply).await?;
            writer.flush().await?;
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
pub struct Server {
    devices: Vec<Bridge>,
}

impl Server {
    pub fn new(config_file: &str) -> std::result::Result<Self, config::ConfigError> {
        let settings = config::Config::builder()
            .add_source(config::File::with_name(config_file))
            .build()?;
        settings.try_deserialize()
    }

    pub async fn run(self) {
        let mut tasks = vec![];
        for mut bridge in self.devices {
            tasks.push(tokio::spawn(async move { bridge.run().await }));
        }

        #[cfg(unix)]
        let mut sigterm = signal(SignalKind::terminate()).unwrap();
        tokio::select! {
            _ = join_all(tasks) => debug!("All tasks finished"),
            _ = tokio::signal::ctrl_c() => debug!("Received Ctrl+C"),
            //#[cfg(unix)]
            _ = sigterm.recv() => debug!("Received SIGTERM"),
        }

        info!("Shutting down");
    }

    pub async fn launch(config_file: &str) -> std::result::Result<(), config::ConfigError> {
        Ok(Self::new(config_file)?.run().await)
    }
}
