//! Network: a P2P connection through iroh (QUIC over UDP, everything is encrypted).
//!
//! Video goes in groups. A group is a keyframe and everything after it up to the next one,
//! and each group gets its own QUIC stream. Inside a stream data is never lost
//! or reordered. If the network cannot keep up, the streamer aborts the whole group
//! and starts a new one: the viewer sees a short hitch, but the delay does not pile up.

use std::collections::VecDeque;
use std::future::{Future, pending};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use iroh::Endpoint;
use iroh::endpoint::{
    Connection, ConnectionError, QuicTransportConfig, RecvStream, SendStream, VarInt, WriteError,
    presets,
};
use tokio::sync::{broadcast, mpsc};
use tokio::time::{Instant, interval, sleep, sleep_until, timeout};

use crate::chat::{self, Desk, Message, News};
use crate::control::BitrateControl;
use crate::lang::{t, tr};
use crate::protocol::{ALPN, Codec, FrameHeader, Link, Packet, VideoInfo, now};
use crate::stats::Stats;

const MAX_VIEWERS: usize = 8;
/// How long to wait for the network to accept a frame before aborting the group.
const STALL: Duration = Duration::from_millis(250);
/// A viewer that lags more than this skips the rest of the group and asks for a fresh frame.
const MAX_LAG: Duration = Duration::from_millis(500);
/// How many frames may wait to be sent to one viewer.
const QUEUE: usize = 16;
/// A viewer cannot write more often than this.
const CHAT_PAUSE: Duration = Duration::from_millis(300);
/// The line with a chat message starts with this. The window with buttons finds it by that.
pub const CHAT_PREFIX: &str = "[chat] ";

// Connection close codes. They tell the viewer the reason.
const CLOSE_END: u32 = 0;
const CLOSE_BAD_LINK: u32 = 1;
const CLOSE_FULL: u32 = 2;
/// The viewer says this to the streamer: there is nothing to play this video with.
const CLOSE_NO_DECODER: u32 = 3;

fn transport(bitrate: u32) -> Result<QuicTransportConfig> {
    // Everything in the send buffer is already getting old. Keep at most 0.4 s of video there.
    let send_window = (bitrate as u64 / 8 * 4 / 10).max(512 * 1024);
    Ok(QuicTransportConfig::builder()
        .max_idle_timeout(Some(Duration::from_secs(12).try_into()?))
        .stream_receive_window(VarInt::from_u32(4 * 1024 * 1024))
        .send_window(send_window)
        // Sound must not pile up either: this holds about a quarter of a second.
        .datagram_send_buffer_size(6 * 1024)
        .build())
}

/// How often the viewer reports the state of the network.
const REPORT: Duration = Duration::from_millis(500);
/// Means "not a single frame arrived during this time".
const NO_FRAMES: i32 = i32::MIN;

struct Viewer {
    packets: mpsc::Sender<Arc<Packet>>,
    connection: Connection,
    control: Arc<Mutex<BitrateControl>>,
}

/// Sends compressed frames to all viewers. The video is encoded once, however many there are.
pub struct Broadcast {
    viewers: Mutex<Vec<Viewer>>,
    max_bitrate: u32,
    /// For testing: imitate a slow channel, bits per second.
    slow_down: Option<u32>,
    /// Orders for the encoder: the current bitrate and whether a keyframe is needed.
    pub bitrate: Arc<AtomicU32>,
    pub keyframe: Arc<AtomicBool>,
    chat: broadcast::Sender<Message>,
    /// How many viewers without a name there have been.
    nameless: AtomicU32,
}

impl Broadcast {
    pub fn new(max_bitrate: u32, slow_down: Option<u32>) -> Self {
        Self {
            viewers: Mutex::default(),
            max_bitrate,
            slow_down,
            bitrate: Arc::new(AtomicU32::new(max_bitrate)),
            keyframe: Arc::default(),
            chat: broadcast::channel(64).0,
            nameless: AtomicU32::new(0),
        }
    }

    /// Shows a chat message to everyone, including the one who wrote it.
    pub fn say(&self, from: &str, text: &str) {
        let text = chat::clean(text, chat::MAX_TEXT);
        if !text.is_empty() {
            println!("{CHAT_PREFIX}{from}: {text}");
            // An error only means that nobody is watching.
            let _ = self.chat.send(Message { from: from.to_owned(), text });
        }
    }

    /// Everyone gets the same video, so we adapt to the weakest network.
    fn update_bitrate(&self) {
        let viewers = self.viewers.lock().unwrap();
        let slowest = viewers
            .iter()
            .filter(|viewer| !viewer.packets.is_closed())
            .map(|viewer| viewer.control.lock().unwrap().bitrate())
            .min();
        self.bitrate.store(slowest.unwrap_or(self.max_bitrate), Relaxed);
    }

    /// Called from the encoder thread and never blocks it.
    pub fn send(&self, packet: Packet) {
        let packet = Arc::new(packet);
        // If a viewer's queue is full, the frame is lost for them, and they notice it by the number.
        // If the viewer has left, remove them from the list.
        self.viewers.lock().unwrap().retain(|viewer| {
            !matches!(
                viewer.packets.try_send(packet.clone()),
                Err(mpsc::error::TrySendError::Closed(_))
            )
        });
    }

    /// Sends a piece of sound to everyone. If the network is busy, old pieces are dropped.
    pub fn send_audio(&self, data: Vec<u8>) {
        for viewer in self.viewers.lock().unwrap().iter() {
            let _ = viewer.connection.send_datagram(data.clone().into());
        }
    }

    fn join(&self, connection: &Connection) -> Option<Seat> {
        let mut viewers = self.viewers.lock().unwrap();
        viewers.retain(|viewer| !viewer.packets.is_closed());
        if viewers.len() >= MAX_VIEWERS {
            return None;
        }
        let (packets, receiver) = mpsc::channel(QUEUE);
        let control = Arc::new(Mutex::new(BitrateControl::new(self.max_bitrate)));
        viewers.push(Viewer { packets, connection: connection.clone(), control: control.clone() });
        drop(viewers);
        self.update_bitrate();
        self.keyframe.store(true, Relaxed);
        Some(Seat { packets: receiver, control })
    }

    fn describe(&self) -> String {
        let mut viewers = self.viewers.lock().unwrap();
        viewers.retain(|viewer| !viewer.packets.is_closed());
        let relayed = viewers.iter().filter(|v| route(&v.connection).0 == Route::Relay).count();
        let count = match relayed {
            0 => t!("viewers: {}", "зрителей {}", viewers.len()),
            _ => t!(
                "viewers: {} (via relay: {relayed})",
                "зрителей {} (через relay: {relayed})",
                viewers.len()
            ),
        };
        let mbit = |bits: u32| bits as f64 / 1e6;
        let (now, max) = (mbit(self.bitrate.load(Relaxed)), mbit(self.max_bitrate));
        t!("bitrate {now:.0} of {max:.0} | {count}", "битрейт {now:.0} из {max:.0} | {count}")
    }
}

/// A viewer's seat: where to take frames from and who watches over their network.
struct Seat {
    packets: mpsc::Receiver<Arc<Packet>>,
    control: Arc<Mutex<BitrateControl>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Route {
    Direct,
    Relay,
    Unknown,
}

/// Which path the data takes now and what the ping is.
fn route(connection: &Connection) -> (Route, Duration) {
    let paths = connection.paths();
    match paths.iter().find(|path| path.is_selected()) {
        Some(path) if path.is_relay() => (Route::Relay, path.rtt()),
        Some(path) => (Route::Direct, path.rtt()),
        None => (Route::Unknown, Duration::ZERO),
    }
}

/// The streamer side. Runs until `stop` completes.
pub async fn host(
    info: VideoInfo,
    bitrate: u32,
    broadcast: Arc<Broadcast>,
    stats: Arc<Stats>,
    on_link: impl FnOnce(&Link),
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let endpoint = Endpoint::builder(presets::N0)
        .alpns(vec![ALPN.to_vec()])
        .transport_config(transport(bitrate)?)
        .bind()
        .await
        .with_context(|| t!("failed to open a network port", "не удалось открыть сетевой порт"))?;

    if timeout(Duration::from_secs(10), endpoint.online()).await.is_err() {
        println!(
            "{}",
            t!(
                "No connection to a relay: the link may only work on the local network",
                "Нет связи с relay: ссылка может работать только в локальной сети"
            )
        );
    }
    let link = Link::new(endpoint.addr())?;
    on_link(&link);

    let mut refresh = interval(Duration::from_secs(1));
    tokio::pin!(stop);
    loop {
        // select! waits for several events at once and runs the branch of the first one to happen.
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let (broadcast, token) = (broadcast.clone(), link.token);
                tokio::spawn(async move {
                    let Ok(connection) = incoming.await else { return };
                    if let Err(error) = serve(connection, info, token, &broadcast).await {
                        println!("{}", t!("Viewer disconnected: {error:#}", "Зритель отключился: {error:#}"));
                    }
                });
            }
            _ = refresh.tick() => stats.set_note(broadcast.describe()),
            _ = &mut stop => break,
        }
    }
    endpoint.close().await;
    Ok(())
}

async fn serve(
    connection: Connection,
    info: VideoInfo,
    token: [u8; 16],
    broadcast: &Broadcast,
) -> Result<()> {
    let hello = async {
        let (send, mut receive) = connection.accept_bi().await?;
        let mut received = [0; 16];
        receive.read_exact(&mut received).await?;
        anyhow::Ok((send, receive, received))
    };
    let (mut send, receive, received) = timeout(Duration::from_secs(10), hello)
        .await
        .with_context(|| t!("the viewer did not introduce itself", "зритель не представился"))??;
    if received != token {
        connection.close(CLOSE_BAD_LINK.into(), b"bad link");
        return Err(anyhow!(t!("wrong secret in the link", "неверный секрет в ссылке")));
    }
    let Some(seat) = broadcast.join(&connection) else {
        connection.close(CLOSE_FULL.into(), b"full");
        return Err(anyhow!(t!(
            "there are already {MAX_VIEWERS} viewers",
            "уже смотрят {MAX_VIEWERS} зрителей"
        )));
    };
    send.write_all(&info.to_bytes()).await?;
    println!("{}", t!("Viewer connected", "Зритель подключился"));

    let result = tokio::select! {
        result = deliver(&connection, seat.packets, &seat.control, broadcast) => result,
        result = answer_pings(send, receive, &seat.control, broadcast) => result,
        never = host_chat(&connection, broadcast) => never,
    };
    // The frame queue is already closed, and this viewer no longer affects the bitrate of others.
    broadcast.update_bitrate();
    // If the connection is closed, the reason is clearer than the error of writing to it.
    match connection.close_reason() {
        Some(ConnectionError::ApplicationClosed(close))
            if close.error_code == VarInt::from_u32(CLOSE_NO_DECODER) =>
        {
            Err(anyhow!(t!(
                "their computer cannot play {}, choose H.264",
                "на том компьютере нечем показать {}, выбери H.264",
                info.codec
            )))
        }
        Some(ConnectionError::ApplicationClosed(_)) => {
            Err(anyhow!(t!("closed the player", "закрыл просмотр")))
        }
        Some(ConnectionError::TimedOut) => Err(anyhow!(t!("connection lost", "пропала связь"))),
        _ => result,
    }
}

/// Sends frames to one viewer.
async fn deliver(
    connection: &Connection,
    mut packets: mpsc::Receiver<Arc<Packet>>,
    control: &Mutex<BitrateControl>,
    broadcast: &Broadcast,
) -> Result<()> {
    let stalled = || {
        control.lock().unwrap().stalled(now());
        broadcast.update_bitrate();
    };
    let mut group: Option<SendStream> = None;
    let mut expected = 0;
    let mut channel_free = Instant::now();
    while let Some(packet) = packets.recv().await {
        // Some frames did not fit into the queue: the old group cannot be continued.
        if packet.seq != expected
            && let Some(mut broken) = group.take()
        {
            let _ = broken.reset(VarInt::from_u32(0));
            stalled();
        }
        expected = packet.seq + 1;

        if packet.key {
            // The old stream closes by itself when replaced and delivers what is left.
            group = Some(connection.open_uni().await?);
        }
        let Some(stream) = &mut group else {
            broadcast.keyframe.store(true, Relaxed);
            continue;
        };
        match timeout(STALL, send_frame(stream, &packet)).await {
            Ok(Ok(())) => {}
            // The viewer fell behind and asked to abort the group.
            Ok(Err(WriteError::Stopped(_))) => {
                group = None;
                broadcast.keyframe.store(true, Relaxed);
            }
            Ok(Err(error)) => return Err(error.into()),
            // The network has not accepted data for too long.
            Err(_) => {
                let _ = stream.reset(VarInt::from_u32(0));
                group = None;
                broadcast.keyframe.store(true, Relaxed);
                stalled();
            }
        }
        if let Some(limit) = broadcast.slow_down {
            let takes = Duration::from_secs_f64(packet.data.len() as f64 * 8.0 / limit as f64);
            // The Windows timer wakes up every 15 ms, so we forgive the channel such a delay,
            // otherwise it would be slower than requested.
            let slack = Duration::from_millis(20);
            channel_free = channel_free.max(Instant::now() - slack) + takes;
            sleep_until(channel_free).await;
        }
    }
    Ok(())
}

async fn send_frame(stream: &mut SendStream, packet: &Packet) -> Result<(), WriteError> {
    let header =
        FrameHeader { len: packet.data.len(), captured: packet.captured, encoded: packet.encoded };
    stream.write_all(&header.to_bytes()).await?;
    stream.write_all(&packet.data).await
}

/// In every ping the viewer reports how long frames were on their way, and we answer
/// with the time on our clock so that they can compare it with theirs.
async fn answer_pings(
    mut send: SendStream,
    mut receive: RecvStream,
    control: &Mutex<BitrateControl>,
    broadcast: &Broadcast,
) -> Result<()> {
    loop {
        let mut report = [0; 4];
        receive.read_exact(&mut report).await?;
        send.write_all(&now().to_le_bytes()).await?;
        let delay = i32::from_le_bytes(report);
        if delay != NO_FRAMES {
            control.lock().unwrap().report(delay as f32 / 10.0, now());
            broadcast.update_bitrate();
        }
    }
}

/// The chat of one viewer on the streamer side. Never ends: the video does not depend on it.
async fn host_chat(connection: &Connection, broadcast: &Broadcast) -> Result<()> {
    let work = async {
        // Versions without a chat never open this stream.
        let (mut send, mut receive) = connection.accept_bi().await?;
        let mut messages = broadcast.chat.subscribe();
        let mut name = chat::clean_name(&chat::read_text(&mut receive).await?);
        if name.is_empty() {
            let number = broadcast.nameless.fetch_add(1, Relaxed) + 1;
            name = t!("Viewer {number}", "Зритель {number}");
        }
        // The first text tells the viewer that the chat works.
        chat::write_text(&mut send, &name).await?;
        let listen = async {
            loop {
                broadcast.say(&name, &chat::read_text(&mut receive).await?);
                sleep(CHAT_PAUSE).await;
            }
        };
        let repeat = async {
            loop {
                match messages.recv().await {
                    Ok(message) => {
                        chat::write_text(&mut send, &message.from).await?;
                        chat::write_text(&mut send, &message.text).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break anyhow::Ok(()),
                }
            }
        };
        tokio::select! {
            result = listen => result,
            result = repeat => result,
        }
    };
    let _: Result<()> = work.await;
    pending().await
}

/// The same on the viewer side.
async fn join_chat(connection: &Connection, desk: Desk) -> Result<()> {
    let Desk { name, mut outgoing, on_news } = desk;
    let work = async {
        let (mut send, mut receive) = connection.open_bi().await?;
        chat::write_text(&mut send, &name).await?;
        // A streamer without a chat will not answer.
        chat::read_text(&mut receive).await?;
        on_news(News::Ready);
        let listen = async {
            loop {
                let from = chat::clean_name(&chat::read_text(&mut receive).await?);
                let text = chat::clean(&chat::read_text(&mut receive).await?, chat::MAX_TEXT);
                on_news(News::Message(Message { from, text }));
            }
        };
        let speak = async {
            while let Some(text) = outgoing.recv().await {
                chat::write_text(&mut send, &text).await?;
            }
            pending().await
        };
        tokio::select! {
            result = listen => result,
            result = speak => result,
        }
    };
    let _: Result<()> = work.await;
    pending().await
}

/// Average travel time of frames since the last report.
#[derive(Default)]
struct Delays(Mutex<(i64, i64)>);

impl Delays {
    fn add(&self, delay: i64) {
        let mut total = self.0.lock().unwrap();
        *total = (total.0.saturating_add(delay), total.1 + 1);
    }

    /// In tenths of a millisecond.
    fn take(&self) -> i32 {
        match std::mem::take(&mut *self.0.lock().unwrap()) {
            (_, 0) => NO_FRAMES,
            (sum, count) => (sum / count / 1000).clamp(-1_000_000_000, 1_000_000_000) as i32,
        }
    }
}

/// What the player needs to work.
pub struct Video {
    pub info: VideoInfo,
    pub packets: mpsc::Receiver<Packet>,
    /// If this flag is raised, the streamer starts over from a fresh keyframe.
    pub skip: Arc<AtomicBool>,
}

/// The viewer side. `can_play` checks that this computer can decode the video.
/// `start` is called once, when the video parameters are known,
/// `on_audio` for every piece of sound, with the clock correction as the second argument.
pub async fn watch(
    link: Link,
    stats: Arc<Stats>,
    can_play: impl FnOnce(Codec) -> Result<()>,
    start: impl FnOnce(Video),
    on_audio: impl FnMut(&[u8], i64),
    desk: Desk,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let endpoint =
        Endpoint::builder(presets::N0).transport_config(transport(0)?).bind().await.with_context(
            || t!("failed to open a network port", "не удалось открыть сетевой порт"),
        )?;
    let result = tokio::select! {
        result = receive_stream(&endpoint, link, stats, can_play, start, on_audio, desk) => result,
        _ = stop => Ok(()),
    };
    // Say goodbye so that the streamer learns at once that we have left.
    let _ = timeout(Duration::from_secs(2), endpoint.close()).await;
    result
}

async fn receive_stream(
    endpoint: &Endpoint,
    link: Link,
    stats: Arc<Stats>,
    can_play: impl FnOnce(Codec) -> Result<()>,
    start: impl FnOnce(Video),
    mut on_audio: impl FnMut(&[u8], i64),
    desk: Desk,
) -> Result<()> {
    let connection = timeout(Duration::from_secs(20), endpoint.connect(link.addr, ALPN))
        .await
        .with_context(|| {
            t!(
                "the streamer is not responding: it is offline or the link has expired",
                "стример не отвечает: он выключен или ссылка устарела"
            )
        })?
        .map_err(|error| {
            // This is how QUIC reports that the streamer has another protocol version.
            if format!("{error:?}").contains("application protocol") {
                anyhow!(t!(
                    "the streamer runs a different version, update the program on both computers",
                    "у стримера другая версия программы, обновите её на обоих компьютерах"
                ))
            } else {
                anyhow!(error).context(t!(
                    "failed to connect to the streamer",
                    "не удалось подключиться к стримеру"
                ))
            }
        })?;

    let hello = async {
        let (mut send, mut receive) = connection.open_bi().await?;
        send.write_all(&link.token).await?;
        let mut info = [0; VideoInfo::BYTES];
        receive.read_exact(&mut info).await?;
        anyhow::Ok((send, receive, info))
    };
    let (mut send, mut receive, info) = match hello.await {
        Ok(hello) => hello,
        // If we were kicked out, the real reason is in the close code.
        Err(error) => return Err(connection.close_reason().map_or(error, explain)),
    };
    let info = VideoInfo::from_bytes(info)?;
    if let Err(error) = can_play(info.codec) {
        connection.close(CLOSE_NO_DECODER.into(), b"no decoder");
        return Err(error);
    }

    let clock = Clock::default();
    clock.measure(&mut send, &mut receive, NO_FRAMES).await?;
    let delays = Delays::default();
    let skip = Arc::new(AtomicBool::new(false));
    // Frames wait for their sound in the player queue, so it holds 0.4 seconds of video.
    let (packets, player) = mpsc::channel(QUEUE.max(info.fps as usize * 2 / 5));
    start(Video { info, packets: player, skip: skip.clone() });

    tokio::select! {
        result = receive_groups(&connection, &clock, &stats, &delays, &skip, packets) => result,
        never = join_chat(&connection, desk) => never,
        reason = async {
            loop {
                match connection.read_datagram().await {
                    Ok(data) => on_audio(&data, clock.offset.load(Relaxed)),
                    Err(error) => break error,
                }
            }
        } => Err(explain(reason)),
        result = async {
            loop {
                let (route, ping) = route(&connection);
                let name = match route {
                    Route::Direct => tr("direct", "напрямую"),
                    Route::Relay => tr("via relay", "через relay"),
                    Route::Unknown => tr("choosing a route", "путь выбирается"),
                };
                stats.set_note(t!("{name}, ping {:.1} ms", "{name}, пинг {:.1} мс", ping.as_secs_f64() * 1000.0));
                sleep(REPORT).await;
                clock.measure(&mut send, &mut receive, delays.take()).await?;
            }
        } => Err(match (connection.close_reason(), result) {
            (Some(reason), _) => explain(reason),
            (None, Err(error)) => error,
            (None, Ok(())) => anyhow!(t!("the streamer stopped responding", "стример перестал отвечать")),
        }),
    }
}

async fn receive_groups(
    connection: &Connection,
    clock: &Clock,
    stats: &Stats,
    delays: &Delays,
    skip: &AtomicBool,
    packets: mpsc::Sender<Packet>,
) -> Result<()> {
    let mut seq = 0;
    loop {
        let mut group = connection.accept_uni().await.map_err(explain)?;
        let mut first = true;
        // A read error means the streamer aborted the group. Then we wait for the next one.
        // If the connection itself is lost, accept_uni will tell.
        loop {
            let mut header = [0; FrameHeader::BYTES];
            if group.read_exact(&mut header).await.is_err() {
                break;
            }
            let header = FrameHeader::from_bytes(header)?;
            let mut data = vec![0; header.len];
            if group.read_exact(&mut data).await.is_err() {
                break;
            }
            stats.bytes.add(data.len() as u64);
            let offset = clock.offset.load(Relaxed);
            let packet = Packet {
                seq,
                key: first,
                captured: header.captured.saturating_sub(offset),
                encoded: header.encoded.saturating_sub(offset),
                received: now(),
                data,
            };
            // The player cannot keep up, and video has piled up. There is no point in showing old frames.
            // A keyframe is never skipped, otherwise we might show nothing at all.
            delays.add(packet.received - packet.encoded);
            let lag = packet.received - packet.captured;
            let too_late = lag > MAX_LAG.as_nanos() as i64 / 100;
            if !first && (too_late || skip.swap(false, Relaxed)) {
                let _ = group.stop(VarInt::from_u32(0));
                break;
            }
            (seq, first) = (seq + 1, false);
            if packets.send(packet).await.is_err() {
                // The player was closed, this is a normal exit.
                return Ok(());
            }
        }
    }
}

/// The difference between the streamer's clock and ours. Without it the delay
/// between two different computers cannot be computed.
#[derive(Default)]
struct Clock {
    offset: AtomicI64,
    /// The latest measurements: how long the answer took and what the difference was.
    recent: Mutex<VecDeque<(i64, i64)>>,
}

impl Clock {
    /// We assume the way there and back takes equal time. The faster the answer came,
    /// the smaller the possible error, so slow answers are ignored. Among the fast ones
    /// we take the newest: the clocks of different PCs slowly drift apart.
    async fn measure(
        &self,
        send: &mut SendStream,
        receive: &mut RecvStream,
        report: i32,
    ) -> Result<()> {
        let sent = now();
        send.write_all(&report.to_le_bytes()).await?;
        let mut answer = [0; 8];
        receive.read_exact(&mut answer).await?;
        let trip = now() - sent;
        self.add(trip, i64::from_le_bytes(answer).saturating_sub(sent + trip / 2));
        Ok(())
    }

    fn add(&self, trip: i64, offset: i64) {
        let mut recent = self.recent.lock().unwrap();
        recent.push_back((trip, offset));
        if recent.len() > 5 {
            recent.pop_front();
        }
        let fastest = recent.iter().map(|(trip, _)| *trip).min().unwrap_or(trip);
        let limit = fastest + fastest / 2 + 5_000; // one and a half times longer plus 0.5 ms
        if let Some((_, offset)) = recent.iter().rev().find(|(trip, _)| *trip <= limit) {
            self.offset.store(*offset, Relaxed);
        }
    }
}

/// Turns a disconnect reason into clear text.
fn explain(error: ConnectionError) -> anyhow::Error {
    match &error {
        ConnectionError::ApplicationClosed(close) => {
            match u32::try_from(close.error_code.into_inner()) {
                Ok(CLOSE_END) => anyhow!(t!("the stream has ended", "стример закончил трансляцию")),
                Ok(CLOSE_BAD_LINK) => anyhow!(t!(
                    "this link is not valid, ask the streamer for a new one",
                    "ссылка не подходит, попроси у стримера новую"
                )),
                Ok(CLOSE_FULL) => {
                    anyhow!(t!("the stream is full", "у стримера уже максимум зрителей"))
                }
                _ => error.into(),
            }
        }
        ConnectionError::TimedOut => {
            anyhow!(t!("lost connection to the streamer", "связь со стримером пропала"))
        }
        _ => error.into(),
    }
}

/// Runs asynchronous code to completion.
pub fn run<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let result = runtime.block_on(work);
    // A normal shutdown would wait for the background stdin read, which may never finish.
    runtime.shutdown_background();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::Pacer;
    use anyhow::ensure;
    use std::sync::atomic::AtomicUsize;

    const INFO: VideoInfo = VideoInfo { size: (1280, 720), fps: 100, codec: Codec::H264 };

    /// A real connection of two nodes on this PC, without the internet or a GPU.
    async fn pair() -> Result<(Endpoint, Link, Arc<Broadcast>)> {
        let endpoint = Endpoint::builder(presets::Minimal)
            .alpns(vec![ALPN.to_vec()])
            .transport_config(transport(10_000_000)?)
            .bind()
            .await?;
        let link = Link::new(endpoint.addr())?;
        let broadcast = Arc::new(Broadcast::new(10_000_000, None));
        let (server, token, shared) = (endpoint.clone(), link.token, broadcast.clone());
        tokio::spawn(async move {
            while let Some(incoming) = server.accept().await {
                let shared = shared.clone();
                tokio::spawn(async move {
                    let connection = incoming.await?;
                    serve(connection, INFO, token, &shared).await
                });
            }
        });
        Ok((endpoint, link, broadcast))
    }

    fn any_codec(_: Codec) -> Result<()> {
        Ok(())
    }

    fn desk(name: &str) -> (Desk, mpsc::UnboundedSender<String>, mpsc::UnboundedReceiver<News>) {
        let (write, outgoing) = mpsc::unbounded_channel();
        let (tell, news) = mpsc::unbounded_channel();
        let on_news = Box::new(move |item| {
            let _ = tell.send(item);
        });
        (Desk { name: name.to_owned(), outgoing, on_news }, write, news)
    }

    /// For tests that are not about the chat.
    fn silent() -> Desk {
        desk("").0
    }

    fn packet(seq: u64, key: bool, size: usize) -> Packet {
        let data = vec![seq as u8; size];
        Packet { seq, key, captured: now(), encoded: now(), received: 0, data }
    }

    #[test]
    fn clock_ignores_slow_answers() {
        let clock = Clock::default();
        clock.add(10_000, 5000);
        // The answer took ten times longer: such a measurement cannot be trusted.
        clock.add(100_000, 70_000);
        assert_eq!(clock.offset.load(Relaxed), 5000);
        // Among the fast ones we take the newest.
        clock.add(12_000, 6000);
        assert_eq!(clock.offset.load(Relaxed), 6000);
        // If the network has become slower for good, old measurements are forgotten.
        for _ in 0..5 {
            clock.add(100_000, 8000);
        }
        assert_eq!(clock.offset.load(Relaxed), 8000);
    }

    #[test]
    fn frames_arrive_in_order_and_start_with_keyframe() -> Result<()> {
        run(async {
            let (host, link, broadcast) = pair().await?;
            let viewer = Endpoint::bind(presets::Minimal).await?;
            let sender = tokio::spawn({
                let broadcast = broadcast.clone();
                async move {
                    for seq in 0.. {
                        // A keyframe only on request, like the real encoder.
                        let key = broadcast.keyframe.swap(false, Relaxed);
                        broadcast.send(packet(seq, key, 20_000));
                        sleep(Duration::from_millis(2)).await;
                    }
                }
            });
            let stats = Arc::new(Stats::default());
            let (out, mut seen) = mpsc::unbounded_channel();
            let start = move |video: Video| {
                assert_eq!(video.info, INFO);
                let mut packets = video.packets;
                tokio::spawn(async move {
                    while let Some(packet) = packets.recv().await {
                        let _ = out.send((packet.key, packet.data));
                    }
                });
            };
            let collect = async {
                let (key, first) = seen.recv().await.context("no frames")?;
                ensure!(key, "the first frame is not a keyframe");
                for step in 1..200u64 {
                    let (_, data) = seen.recv().await.context("frames ended")?;
                    ensure!(data.len() == 20_000 && data[0] == first[0].wrapping_add(step as u8));
                }
                Ok(())
            };
            let result = timeout(Duration::from_secs(20), async {
                tokio::select! {
                    result = receive_stream(&viewer, link, stats, any_codec, start, |_, _| {}, silent()) => result,
                    result = collect => result,
                }
            })
            .await?;
            sender.abort();
            host.close().await;
            result
        })
    }

    #[test]
    fn slow_viewer_gets_keyframe_after_gap() -> Result<()> {
        run(async {
            let (host, link, broadcast) = pair().await?;
            let viewer = Endpoint::bind(presets::Minimal).await?;
            let keys = Arc::new(AtomicUsize::new(0));
            let counter = keys.clone();
            let worst_lag = Arc::new(AtomicI64::new(0));
            let worst = worst_lag.clone();
            // The player shows frames many times slower than they arrive.
            let start = move |video: Video| {
                let pacer = Pacer::new(video.packets, Arc::default(), video.skip, true);
                std::thread::spawn(move || {
                    for packet in pacer {
                        counter.fetch_add(packet.key as usize, Relaxed);
                        worst.fetch_max(now() - packet.captured, Relaxed);
                        std::thread::sleep(Duration::from_millis(30));
                    }
                });
            };
            let send = async {
                for seq in 0..1500 {
                    let key = broadcast.keyframe.swap(false, Relaxed);
                    broadcast.send(packet(seq, key, 200_000));
                    sleep(Duration::from_millis(2)).await;
                }
                Ok(())
            };
            tokio::select! {
                result = receive_stream(&viewer, link, Arc::default(), any_codec, start, |_, _| {}, silent()) => result?,
                result = send => { let _: Result<()> = result; }
            }
            host.close().await;
            ensure!(keys.load(Relaxed) >= 2, "groups were not renewed: {}", keys.load(Relaxed));
            // The 500 ms threshold, plus showing one frame, plus a margin for a busy PC.
            let lag = worst_lag.load(Relaxed) / 10_000;
            ensure!(lag < 1500, "latency grew to {lag} ms");
            Ok(())
        })
    }

    #[test]
    fn audio_reaches_viewer() -> Result<()> {
        run(async {
            let (host, link, broadcast) = pair().await?;
            let viewer = Endpoint::bind(presets::Minimal).await?;
            let sender = async {
                for seq in 0u32.. {
                    broadcast.send_audio(seq.to_le_bytes().to_vec());
                    sleep(Duration::from_millis(10)).await;
                }
                Ok(())
            };
            let (out, mut heard) = mpsc::unbounded_channel();
            let on_audio = move |data: &[u8], _| {
                let _ = out.send(data.to_vec());
            };
            let collect = async {
                for _ in 0..50 {
                    let data = heard.recv().await.context("sound ended")?;
                    ensure!(data.len() == 4);
                }
                Ok(())
            };
            // Keep the video receiver, otherwise the viewer would decide that the player was closed.
            let mut video = None;
            let start = |opened: Video| video = Some(opened);
            let work = async {
                tokio::select! {
                    result = receive_stream(&viewer, link, Arc::default(), any_codec, start, on_audio, silent()) => result,
                    result = sender => result,
                    result = collect => result,
                }
            };
            timeout(Duration::from_secs(20), work).await??;
            drop(video);
            host.close().await;
            Ok(())
        })
    }

    #[test]
    fn everyone_sees_chat_messages() -> Result<()> {
        async fn next(news: &mut mpsc::UnboundedReceiver<News>) -> Result<String> {
            Ok(match news.recv().await.context("the chat has ended")? {
                News::Ready => "ready".into(),
                News::Message(message) => format!("{}: {}", message.from, message.text),
            })
        }
        run(async {
            let (host, link, broadcast) = pair().await?;
            let (first, second) =
                (Endpoint::bind(presets::Minimal).await?, Endpoint::bind(presets::Minimal).await?);
            let (anna_desk, anna, mut anna_news) = desk(" Anna:\n");
            let (guest_desk, guest, mut guest_news) = desk("");
            // Keep the video receivers, otherwise the viewers would leave.
            let (mut one, mut two) = (None, None);
            let start_one = |opened: Video| one = Some(opened);
            let start_two = |opened: Video| two = Some(opened);
            let talk = async {
                ensure!(next(&mut anna_news).await? == "ready");
                ensure!(next(&mut guest_news).await? == "ready");
                anna.send("hi\n\u{7}there".into())?;
                for news in [&mut anna_news, &mut guest_news] {
                    ensure!(next(news).await? == "Anna: hi  there");
                }
                // An empty message is not shown to anyone.
                guest.send("  ".into())?;
                guest.send("привет".into())?;
                for news in [&mut anna_news, &mut guest_news] {
                    ensure!(next(news).await? == "Viewer 1: привет");
                }
                broadcast.say("Streamer", "hello");
                for news in [&mut anna_news, &mut guest_news] {
                    ensure!(next(news).await? == "Streamer: hello");
                }
                Ok(())
            };
            let stats = Arc::<Stats>::default();
            let work = async {
                tokio::select! {
                    result = receive_stream(&first, link.clone(), stats.clone(), any_codec, start_one, |_, _| {}, anna_desk) => result,
                    result = receive_stream(&second, link, stats.clone(), any_codec, start_two, |_, _| {}, guest_desk) => result,
                    result = talk => result,
                }
            };
            let result = timeout(Duration::from_secs(20), work).await?;
            drop((one, two));
            host.close().await;
            result
        })
    }

    #[test]
    fn streamer_learns_that_viewer_has_no_decoder() -> Result<()> {
        run(async {
            let host = Endpoint::builder(presets::Minimal)
                .alpns(vec![ALPN.to_vec()])
                .transport_config(transport(10_000_000)?)
                .bind()
                .await?;
            let link = Link::new(host.addr())?;
            let broadcast = Broadcast::new(10_000_000, None);
            let info = VideoInfo { codec: Codec::H265, ..INFO };
            let serving = async {
                let incoming = host.accept().await.context("nobody came")?;
                serve(incoming.await?, info, link.token, &broadcast).await
            };
            let viewer = Endpoint::bind(presets::Minimal).await?;
            let refuse = |codec| match codec {
                Codec::H265 => Err(anyhow!("no decoder")),
                Codec::H264 => Ok(()),
            };
            let start = |_: Video| panic!("started without a decoder");
            let stats = Arc::default();
            let watching =
                receive_stream(&viewer, link.clone(), stats, refuse, start, |_, _| {}, silent());
            let (served, watched) =
                timeout(Duration::from_secs(20), async { tokio::join!(serving, watching) }).await?;
            ensure!(watched.unwrap_err().to_string() == "no decoder");
            let served = served.unwrap_err().to_string();
            ensure!(served.contains("cannot play H.265"), "{served}");
            Ok(())
        })
    }

    #[test]
    fn wrong_token_is_refused() -> Result<()> {
        run(async {
            let (host, link, broadcast) = pair().await?;
            let viewer = Endpoint::bind(presets::Minimal).await?;
            let link = Link { token: [0; 16], ..link };
            let start = |_: Video| panic!("let in without the secret");
            let stats = Arc::default();
            let error = receive_stream(&viewer, link, stats, any_codec, start, |_, _| {}, silent())
                .await
                .unwrap_err();
            ensure!(error.to_string().contains("this link is not valid"), "{error:#}");
            ensure!(broadcast.viewers.lock().unwrap().is_empty());
            host.close().await;
            Ok(())
        })
    }
}
