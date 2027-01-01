//! A stand-in for `auroval-agent serve` that runs on Linux: encodes a moving
//! test pattern with ffmpeg's libx264 (libx265 when the client asks for
//! HEVC) and speaks the real protocol. For
//! testing the client without a Mac:
//!
//!     cargo run --example fake_host -- [--port 4500] [--pair-code 123456]
//!         [--frames N] [--size 1280x720] [--fps 30] [--switch-every SECS]
//!     cargo run --bin auroval -- pair 127.0.0.1 --code 123456 --name fake
//!     cargo run --bin auroval -- fake
//!
//! It makes a new identity on every start and keeps paired clients in
//! memory, so pair again after restarting it (`auroval pair` replaces the
//! old entry) — unless you give it `--state DIR`: then it keeps both there,
//! like a real host across a restart. Pairing stays open with `--pair-code` (default 123456) for 3
//! wrong codes. With `--frames N` it exits after one session of N frames.
//!
//! `--close-code N` ends the session with that QUIC close code (default 0,
//! "bye"); 4 is what a Mac host sends when it shuts down.
//!
//! `--switch-every` pretends the Mac goes back and forth between the login
//! window and the desktop, to see the client's view-only state.
//!
//! `--announce NAME` announces it on the LAN over mDNS, like the Mac daemon.
//!
//! `--outage AT:FOR` cuts the network for FOR seconds, AT seconds into the
//! first session: everything from the host to the client is lost (like the
//! netem tests on traffic from the Mac); `AT:FOR:both` loses both ways. The
//! host then listens behind a small relay on `--port`, which acts like a NAT
//! (each client port gets its own port towards the host), so a client that
//! moves to a new port shows up as one.
//!
//! With clipboard sync on, it hands every text the client copies back with
//! " ✓" added, as if the Mac copied that. With `--send-files PATH` it sends
//! the file or folder at PATH a second into each session, as if it was
//! copied in Finder.
//!
//! In `match` (`--display match` on the client) it pretends the Mac
//! switched to a mode of exactly the window's size: the picture then comes
//! at the window's size, unscaled.
//!
//! When the client wants sound, it plays a beep: 440 Hz, a quarter second
//! every second, as Opus from ffmpeg's libopus.
//!
//! `--mic` takes the client's microphone and says, for every second with
//! packets in it, how many came and how old the oldest was compared with the
//! newest: live speech is a second's worth at most, a backlog is more.

#[cfg(target_os = "linux")]
fn main() {
    if let Err(e) = linux::main() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
mod linux {
    use std::net::SocketAddr;
    use std::time::{Duration, Instant};

    use auroval_proto::quic;
    use std::sync::OnceLock;

    use anyhow::{Context, anyhow, bail};
    use auroval_proto::trust::{Fingerprint, Identity, Role, start_pake};
    use auroval_proto::{
        AUDIO_FRAMES, AUDIO_RATE, AudioPacket, CLOSE_CODEC, CLOSE_NOT_PAIRED, CLOSE_PAIRING_CLOSED,
        CLOSE_WRONG_CODE, ClientControl, Codec, DisplayMode, Hello, HostControl, HostTiming,
        InputEvent, Intent, PROTOCOL_VERSION, PairMsg, SessionKind, VideoFrame, Welcome,
        picture_size, worth_resizing,
    };
    use ffmpeg_next as ffmpeg;

    /// Picture size and rate, from `--size` and `--fps`.
    #[derive(Clone, Copy)]
    struct Format {
        w: u32,
        h: u32,
        fps: u32,
    }

    /// Announces the host on the LAN like the Mac daemon does (`--announce
    /// NAME`), with mdns-sd instead of Bonjour.
    fn announce(name: &str, port: u16, fp: &Fingerprint) -> anyhow::Result<mdns_sd::ServiceDaemon> {
        use auroval_proto::discovery;
        let mdns = mdns_sd::ServiceDaemon::new()?;
        let txt: std::collections::HashMap<String, String> = discovery::txt_entries(fp)
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        let info = mdns_sd::ServiceInfo::new(
            discovery::SERVICE_FQDN,
            name,
            "auroval-fake.local.",
            "",
            port,
            txt,
        )?
        .enable_addr_auto();
        mdns.register(info)?;
        println!("announced as {name:?} ({})", discovery::SERVICE);
        Ok(mdns)
    }

    /// What `--send-files` names.
    static SEND_FILES: OnceLock<std::path::PathBuf> = OnceLock::new();

    /// Sends `path` as a copy of files, on a stream of its own, like the
    /// Mac's outbox.
    async fn send_files(conn: quinn::Connection, path: &std::path::Path) -> anyhow::Result<()> {
        let (offer, sources, _) = auroval_proto::files::scan(&[path.to_path_buf()])?;
        let mut s = conn.open_uni().await?;
        let _ = s.set_priority(-1);
        quic::send(&mut s, &offer)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        for source in sources {
            s.write_all(&std::fs::read(source)?).await?;
        }
        s.finish()?;
        println!(
            "  files → client: {}",
            auroval_proto::files::summary(&offer)
        );
        Ok(())
    }

    /// Our "host clock": microseconds since start.
    fn now_us() -> u64 {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_micros() as u64
    }

    /// The login outcome named by `--login-reply` (default "typed").
    fn login_result(kind: &str) -> auroval_proto::LoginResult {
        use auroval_proto::LoginResult::*;
        match kind {
            "refused" => Refused,
            "off" => ScreenSharingOff,
            "none" => NoAccountLogin {
                offered: vec![33, 36],
            },
            "toomany" => TooMany { retry_secs: 42 },
            "timeout" => TimedOut,
            _ => Typed,
        }
    }

    pub fn main() -> anyhow::Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let get = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .and_then(|i| args.get(i + 1))
        };
        let port: u16 = get("--port").map_or(Ok(4500), |p| p.parse())?;
        let code = get("--pair-code")
            .cloned()
            .unwrap_or_else(|| "123456".into());
        let frames: Option<u64> = get("--frames").map(|n| n.parse()).transpose()?;
        let (w, h) = match get("--size") {
            Some(s) => {
                let (w, h) = s.split_once('x').context("--size wants WxH")?;
                (w.parse()?, h.parse()?)
            }
            None => (1280, 720),
        };
        let fps: u32 = get("--fps").map_or(Ok(30), |f| f.parse())?;
        let format = Format { w, h, fps };
        let switch_every: Option<u64> = get("--switch-every").map(|n| n.parse()).transpose()?;
        let close_code: u32 = get("--close-code").map_or(Ok(0), |c| c.parse())?;
        let state = get("--state").map(std::path::PathBuf::from);
        let outage = get("--outage").map(|o| Outage::parse(o)).transpose()?;
        // Login at the login window (#72): start at the login window, and
        // which outcome to send back for a credential request.
        let login_window = args.iter().any(|a| a == "--login-window");
        let login_reply = get("--login-reply")
            .cloned()
            .unwrap_or_else(|| "typed".into());
        if let Some(p) = get("--send-files") {
            let _ = SEND_FILES.set(std::path::PathBuf::from(p));
        }

        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(async {
            let id = match &state {
                Some(dir) => Identity::load_or_create(dir, "host")?,
                None => Identity::generate()?,
            };
            let host = id.fingerprint();
            let listen = match &outage {
                Some(_) => SocketAddr::from(([127, 0, 0, 1], 0)),
                None => SocketAddr::from(([0, 0, 0, 0], port)),
            };
            let endpoint = quic::server_endpoint(listen, &id).map_err(|e| anyhow!("{e}"))?;
            if let Some(o) = &outage {
                relay(port, endpoint.local_addr()?, o.clone()).await?;
            }
            // Lives as long as the host: dropping it stops answering.
            let _mdns = match get("--announce") {
                Some(name) => Some(announce(name, port, &host)?),
                None => None,
            };
            println!(
                "fake host {} on UDP {port}, pairing code {code}, {w}x{h}@{fps}",
                host.short()
            );
            let mut pairing = Pairing {
                code,
                tries_left: 3,
                paired: state
                    .as_ref()
                    .and_then(|d| std::fs::read_to_string(d.join("paired")).ok())
                    .map(|t| t.lines().filter_map(|l| l.parse().ok()).collect())
                    .unwrap_or_default(),
                state: state.clone(),
            };
            while let Some(incoming) = endpoint.accept().await {
                let Ok(conn) = incoming.await else { continue };
                println!("{}: connected", conn.remote_address());
                let (send, recv, clipboard, codec, audio) =
                    match admit(&conn, &mut pairing, &host).await {
                        Ok(Some(streams)) => streams,
                        Ok(None) => continue, // paired
                        Err(e) => {
                            println!("  refused: {e:#}");
                            continue;
                        }
                    };
                if audio {
                    beep(conn.clone());
                }
                if let Some(o) = &outage {
                    o.arm();
                }
                let opts = (
                    frames,
                    format,
                    switch_every,
                    close_code,
                    clipboard,
                    codec,
                    login_window,
                    login_reply.clone(),
                );
                match session(&conn, send, recv, opts).await {
                    Ok(()) => println!("disconnected"),
                    Err(e) => println!("session ended: {e:#}"),
                }
                // How the real daemon decides between locking now and
                // waiting for the client to come back.
                match conn.close_reason() {
                    Some(quinn::ConnectionError::ApplicationClosed(c))
                        if c.error_code == auroval_proto::CLOSE_LINK_LOST.into() =>
                    {
                        println!("  the client lost the link")
                    }
                    Some(quinn::ConnectionError::ApplicationClosed(_)) => {
                        println!("  the client said goodbye")
                    }
                    Some(quinn::ConnectionError::TimedOut) => println!("  the link went quiet"),
                    _ => {}
                }
                conn.close(close_code.into(), b"bye");
                if frames.is_some() {
                    endpoint.wait_idle().await;
                    break;
                }
            }
            Ok(())
        })
    }

    /// A network outage to fake (`--outage`), once.
    #[derive(Clone)]
    struct Outage {
        at: Duration,
        length: Duration,
        both: bool,
        /// When it starts and ends, once the first session is up.
        window: std::sync::Arc<OnceLock<(Instant, Instant)>>,
    }

    impl Outage {
        fn parse(spec: &str) -> anyhow::Result<Self> {
            let mut parts = spec.split(':');
            let mut secs = || -> anyhow::Result<Duration> {
                let s = parts.next().context("--outage wants AT:FOR[:both]")?;
                Ok(Duration::from_secs_f64(s.parse()?))
            };
            let (at, length) = (secs()?, secs()?);
            let both = match parts.next() {
                None => false,
                Some("both") => true,
                Some(other) => bail!("--outage: {other:?}? Only `both` goes there"),
            };
            Ok(Self {
                at,
                length,
                both,
                window: Default::default(),
            })
        }

        /// A session started: the outage counts from here (the first time).
        fn arm(&self) {
            let start = Instant::now() + self.at;
            if self.window.set((start, start + self.length)).is_ok() {
                println!(
                    "  outage in {:.1} s, for {:.1} s{}",
                    self.at.as_secs_f64(),
                    self.length.as_secs_f64(),
                    if self.both { ", both ways" } else { "" }
                );
            }
        }

        /// Whether a packet in this direction is lost now.
        fn lost(&self, to_client: bool) -> bool {
            let Some(&(from, until)) = self.window.get() else {
                return false;
            };
            let now = Instant::now();
            (to_client || self.both) && now >= from && now < until
        }
    }

    /// Relays UDP between clients on `port` and the host at `host`, losing
    /// packets during the `outage`. Each client address gets its own socket
    /// towards the host, like a NAT.
    async fn relay(port: u16, host: SocketAddr, outage: Outage) -> anyhow::Result<()> {
        use std::collections::HashMap;
        use std::sync::Arc;
        use tokio::net::UdpSocket;
        let front = Arc::new(UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], port))).await?);
        tokio::spawn(async move {
            let mut backs: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
            let mut buf = vec![0u8; 65536];
            let mut logged = false;
            loop {
                let Ok((n, client)) = front.recv_from(&mut buf).await else {
                    continue;
                };
                let back = match backs.get(&client) {
                    Some(b) => b.clone(),
                    None => {
                        let Ok(back) = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await
                        else {
                            continue;
                        };
                        if back.connect(host).await.is_err() {
                            continue;
                        }
                        let back = Arc::new(back);
                        backs.insert(client, back.clone());
                        let (front, from_host, outage) =
                            (front.clone(), back.clone(), outage.clone());
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 65536];
                            while let Ok(n) = from_host.recv(&mut buf).await {
                                if !outage.lost(true) {
                                    let _ = front.send_to(&buf[..n], client).await;
                                }
                            }
                        });
                        back
                    }
                };
                let lost = outage.lost(true);
                if lost != logged {
                    println!("  network {}", if lost { "out" } else { "back" });
                    logged = lost;
                }
                if !outage.lost(false) {
                    let _ = back.send(&buf[..n]).await;
                }
            }
        });
        Ok(())
    }

    /// Pairing state, in memory.
    struct Pairing {
        code: String,
        tries_left: u32,
        paired: Vec<Fingerprint>,
        /// Where `paired` is kept, with `--state`.
        state: Option<std::path::PathBuf>,
    }

    /// Sends a beep (440 Hz, a quarter second every second) as Opus
    /// datagrams, 10 ms each, until the connection closes.
    fn beep(conn: quinn::Connection) {
        std::thread::spawn(move || {
            if let Err(e) = beep_until_closed(&conn) {
                println!("  sound: {e:#}");
            }
        });
    }

    fn beep_until_closed(conn: &quinn::Connection) -> anyhow::Result<()> {
        use ffmpeg::format::{Sample, sample::Type};
        ffmpeg::init()?;
        let codec = ffmpeg::encoder::find_by_name("libopus").context("no libopus in ffmpeg")?;
        let mut ctx = ffmpeg::codec::context::Context::new_with_codec(codec)
            .encoder()
            .audio()?;
        ctx.set_rate(AUDIO_RATE as i32);
        ctx.set_format(Sample::F32(Type::Packed));
        ctx.set_channel_layout(ffmpeg::ChannelLayout::STEREO);
        ctx.set_bit_rate(128_000);
        let mut opts = ffmpeg::Dictionary::new();
        opts.set("frame_duration", "10");
        opts.set("application", "lowdelay");
        let mut enc = ctx.open_with(opts)?;
        let n = AUDIO_FRAMES as usize;
        let start = Instant::now();
        let mut seq = 0u32;
        for k in 0u64.. {
            let mut frame = ffmpeg::frame::Audio::new(
                Sample::F32(Type::Packed),
                n,
                ffmpeg::ChannelLayout::STEREO,
            );
            frame.set_rate(AUDIO_RATE);
            frame.set_pts(Some((k * n as u64) as i64));
            let samples: &mut [f32] = unsafe {
                std::slice::from_raw_parts_mut(frame.data_mut(0).as_mut_ptr().cast(), 2 * n)
            };
            for i in 0..n {
                let at = k * n as u64 + i as u64;
                let on = at % u64::from(AUDIO_RATE) < u64::from(AUDIO_RATE) / 4;
                let t = at as f32 / AUDIO_RATE as f32;
                let v = if on {
                    0.2 * (std::f32::consts::TAU * 440.0 * t).sin()
                } else {
                    0.0
                };
                samples[2 * i] = v;
                samples[2 * i + 1] = v;
            }
            let captured_us = now_us();
            enc.send_frame(&frame)?;
            let mut packet = ffmpeg::Packet::empty();
            while enc.receive_packet(&mut packet).is_ok() {
                let data = packet.data().unwrap_or_default().to_vec();
                let datagram = AudioPacket {
                    seq,
                    captured_us,
                    data,
                }
                .to_datagram()?;
                seq = seq.wrapping_add(1);
                if conn.send_datagram(datagram.into()).is_err() {
                    return Ok(()); // closed
                }
            }
            let due = start + Duration::from_millis((k + 1) * 10);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        Ok(())
    }

    /// The host's side of the handshake, like `session::admit` on the Mac:
    /// the control stream for a paired client, `None` after a pairing.
    async fn admit(
        conn: &quinn::Connection,
        p: &mut Pairing,
        host: &Fingerprint,
    ) -> anyhow::Result<Option<(quinn::SendStream, quinn::RecvStream, bool, Codec, bool)>> {
        let client = quic::peer_fingerprint(conn).context("no client certificate")?;
        let (mut send, mut recv) = conn.accept_bi().await?;
        let hello: Hello = quic::recv(&mut recv).await?.context("no hello")?;
        match hello.intent {
            Intent::Connect {
                clipboard,
                codecs,
                audio,
                ..
            } if p.paired.contains(&client) => {
                println!("  clipboard sync {}", if clipboard { "on" } else { "off" });
                println!("  sound {}", if audio { "on" } else { "off" });
                // libx264, and libx265 when this ffmpeg has it.
                let mut ours = vec![Codec::H264];
                if ffmpeg::encoder::find_by_name("libx265").is_some() {
                    ours.extend([Codec::Hevc, Codec::Hevc444]);
                }
                let Some(codec) = Codec::pick(&codecs, &ours) else {
                    conn.close(CLOSE_CODEC.into(), b"no video format in common");
                    bail!("client decodes {codecs:?}; we send {ours:?}");
                };
                println!("  video: {codec}");
                Ok(Some((send, recv, clipboard, codec, audio)))
            }
            Intent::Connect { .. } => {
                conn.close(CLOSE_NOT_PAIRED.into(), b"not paired");
                bail!("client {} isn't paired", client.short());
            }
            Intent::Pair { name } => {
                if p.tries_left == 0 {
                    conn.close(CLOSE_PAIRING_CLOSED.into(), b"pairing closed");
                    bail!("pairing is closed");
                }
                let Some(PairMsg::Spake(theirs)) = quic::recv(&mut recv).await? else {
                    bail!("expected a pairing message");
                };
                let (pake, ours) = start_pake(&p.code);
                quic::send(&mut send, &PairMsg::Spake(ours)).await?;
                let key = pake.finish(&theirs).ok();
                let Some(PairMsg::Confirm(mac)) = quic::recv(&mut recv).await? else {
                    bail!("expected a confirmation");
                };
                let Some(key) = key.filter(|k| k.verify(Role::Client, &client, host, &mac)) else {
                    p.tries_left -= 1;
                    conn.close(CLOSE_WRONG_CODE.into(), b"wrong code");
                    bail!("wrong code from {name:?} ({} tries left)", p.tries_left);
                };
                p.paired.push(client);
                if let Some(dir) = &p.state {
                    let text: String = p.paired.iter().map(|f| format!("{f}\n")).collect();
                    std::fs::write(dir.join("paired"), text)?;
                }
                quic::send(
                    &mut send,
                    &PairMsg::Paired {
                        name: "fake host".into(),
                        confirm: key.confirm(Role::Host, &client, host),
                    },
                )
                .await?;
                let _ = send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                println!("  paired with {name} ({})", client.short());
                Ok(None)
            }
        }
    }

    async fn session(
        conn: &quinn::Connection,
        mut ctl_send: quinn::SendStream,
        mut ctl_recv: quinn::RecvStream,
        (limit, format, switch_every, close_code, clipboard, codec, login_window, login_reply): (
            Option<u64>,
            Format,
            Option<u64>,
            u32,
            bool,
            Codec,
            bool,
            String,
        ),
    ) -> anyhow::Result<()> {
        let Format { w, h, fps } = format;
        let welcome = Welcome {
            version: PROTOCOL_VERSION,
            width: w,
            height: h,
            codec,
            mic: std::env::args().any(|a| a == "--mic"),
        };
        quic::send(&mut ctl_send, &welcome).await?;
        if welcome.mic {
            tokio::spawn(count_mic(conn.clone()));
        }
        let mut video = conn.open_uni().await?;
        if let Some(path) = SEND_FILES.get().filter(|_| clipboard) {
            let conn = conn.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if let Err(e) = send_files(conn, path).await {
                    println!("  files: {e:#}");
                }
            });
        }

        // One writer for the control stream; pongs and session changes
        // queue up for it.
        let (out, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<HostControl>();
        tokio::spawn(async move {
            while let Some(msg) = out_rx.recv().await {
                if quic::send(&mut ctl_send, &msg).await.is_err() {
                    break;
                }
            }
        });
        // At the login window (#72) the client shows the login form and we
        // answer its credential requests; otherwise a normal user session.
        let start_kind = if login_window {
            SessionKind::LoginWindow
        } else {
            SessionKind::User
        };
        let _ = out.send(HostControl::Session(start_kind));
        // Like a Mac that can read its pointer: one shape (a 16×16 square,
        // white with a black edge), so the client draws the pointer itself.
        let rgba: Vec<u8> = (0..16 * 16)
            .flat_map(|i| {
                let (x, y) = (i % 16, i / 16);
                let edge = x == 0 || y == 0 || x == 15 || y == 15;
                if edge {
                    [0, 0, 0, 255]
                } else {
                    [255, 255, 255, 255]
                }
            })
            .collect();
        let _ = out.send(HostControl::CursorImage(auroval_proto::CursorImage {
            id: 1,
            width: 16,
            height: 16,
            hot_x: 0,
            hot_y: 0,
            rgba,
        }));
        if let Some(secs) = switch_every {
            let out = out.clone();
            tokio::spawn(async move {
                let mut kind = SessionKind::User;
                loop {
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                    kind = match kind {
                        SessionKind::User => SessionKind::LoginWindow,
                        SessionKind::LoginWindow => SessionKind::User,
                    };
                    println!("  pretending: {kind:?}");
                    if out.send(HostControl::Session(kind)).is_err() {
                        break;
                    }
                }
            });
        }
        let (kf_tx, mut kf_rx) = tokio::sync::mpsc::unbounded_channel();
        let (view_tx, mut view_rx) = tokio::sync::mpsc::unbounded_channel();
        let (display_tx, mut display_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(Some(msg)) = quic::recv(&mut ctl_recv).await {
                match msg {
                    ClientControl::RequestKeyframe => {
                        println!("  client asked for a keyframe");
                        let _ = kf_tx.send(());
                    }
                    ClientControl::ViewSize { width, height } => {
                        let _ = view_tx.send((width, height));
                    }
                    ClientControl::Display(mode) => {
                        println!("  display: {}", mode.name());
                        let _ = display_tx.send(mode);
                    }
                    ClientControl::Ping { client_us } => {
                        let pong = HostControl::Pong {
                            client_us,
                            host_us: now_us(),
                        };
                        if out.send(pong).is_err() {
                            break;
                        }
                    }
                    // Hands every copy back with " ✓" added, so a test sees
                    // both directions (and any echo).
                    ClientControl::Clipboard(text) => {
                        println!("  clipboard from client: {} bytes", text.len());
                        if !clipboard {
                            println!("  clipboard: the client said off but sent one anyway");
                        } else if out
                            .send(HostControl::Clipboard(format!("{text} ✓")))
                            .is_err()
                        {
                            break;
                        }
                    }
                    // Login at the login window (#72): we only see the
                    // lengths, never the account or password. The reply
                    // (and, for "typed", the switch to the user session) is
                    // what the real daemon would send.
                    ClientControl::LogIn(creds) => {
                        println!(
                            "  login request: account {} chars, password {} chars",
                            creds.account.chars().count(),
                            creds.password.chars().count()
                        );
                        let result = login_result(&login_reply);
                        let typed = matches!(result, auroval_proto::LoginResult::Typed);
                        if out.send(HostControl::LogIn(result)).is_err() {
                            break;
                        }
                        if typed {
                            // The login completed: the desktop appears.
                            let _ = out.send(HostControl::Session(SessionKind::User));
                        }
                    }
                }
            }
        });
        // Print input events (mouse moves are too chatty to show).
        let input_conn = conn.clone();
        tokio::spawn(async move {
            let Ok(mut stream) = input_conn.accept_uni().await else {
                return;
            };
            while let Ok(Some(event)) = quic::recv::<InputEvent>(&mut stream).await {
                if !matches!(event, InputEvent::MouseMove { .. }) {
                    println!("  input: {event:?}");
                }
            }
        });

        let mut encoder = Encoder::new(format, codec)?;
        let start = Instant::now();
        let mut n = 0u64;
        let mut display_mode = DisplayMode::Fit;
        let mut last_view = None;
        loop {
            if limit.is_some_and(|l| n >= l) {
                if close_code != 0 {
                    // Like a host shutting down: close right away, mid-stream.
                    return Ok(());
                }
                video.finish()?;
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                return Ok(());
            }
            let mut force_key = kf_rx.try_recv().is_ok();
            // The client's window changed: encode at the size that fits it,
            // like the Mac does (a new encoder starts with a keyframe).
            let mut changed = false;
            while let Ok(view) = view_rx.try_recv() {
                last_view = Some(view);
                changed = true;
            }
            while let Ok(mode) = display_rx.try_recv() {
                display_mode = mode;
                changed = true;
            }
            if let Some(view) = last_view.filter(|_| changed) {
                // Match: as if the Mac had a mode of the window's size.
                let display = match display_mode {
                    DisplayMode::Fit => (w, h),
                    DisplayMode::Match => (view.0 & !1, view.1 & !1),
                };
                let wanted = picture_size(display, Some(view));
                if worth_resizing((encoder.w as u32, encoder.h as u32), wanted) {
                    println!(
                        "  picture {}x{} (window {}x{})",
                        wanted.0, wanted.1, view.0, view.1
                    );
                    encoder = Encoder::new(
                        Format {
                            w: wanted.0,
                            h: wanted.1,
                            fps,
                        },
                        codec,
                    )?;
                    force_key = true;
                }
            }
            let captured_us = now_us();
            let packets = encoder.encode(n, force_key)?;
            let encoded_us = now_us();
            for (data, keyframe) in packets {
                let pts_us = n * 1_000_000 / u64::from(fps);
                let timing = HostTiming {
                    captured_us,
                    delivered_us: captured_us,
                    submitted_us: captured_us,
                    encoded_us,
                    sent_us: now_us(),
                };
                if quic::send(
                    &mut video,
                    &VideoFrame {
                        pts_us,
                        keyframe,
                        timing,
                        data,
                    },
                )
                .await
                .is_err()
                {
                    return Ok(());
                }
            }
            n += 1;
            let due = start + Duration::from_micros(n * 1_000_000 / u64::from(fps));
            tokio::time::sleep_until(due.into()).await;
        }
    }

    /// Takes the client's microphone; see `--mic` at the top.
    async fn count_mic(conn: quinn::Connection) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let (mut count, mut bytes, mut oldest, mut newest) = (0u32, 0usize, u64::MAX, 0u64);
        loop {
            tokio::select! {
                got = conn.read_datagram() => {
                    let Ok(got) = got else { return };
                    if let Ok(p) = AudioPacket::from_datagram(&got) {
                        count += 1;
                        bytes += p.data.len();
                        oldest = oldest.min(p.captured_us);
                        newest = newest.max(p.captured_us);
                    }
                }
                _ = tick.tick() => {
                    if count > 0 {
                        println!(
                            "  mic: {count} packets, {} bytes each, over {} ms",
                            bytes / count as usize,
                            (newest - oldest) / 1000
                        );
                    }
                    (count, bytes, oldest, newest) = (0, 0, u64::MAX, 0);
                }
            }
        }
    }

    struct Encoder {
        inner: ffmpeg::encoder::Video,
        frame: ffmpeg::frame::Video,
        w: usize,
        h: usize,
    }

    impl Encoder {
        fn new(Format { w, h, fps }: Format, video: Codec) -> anyhow::Result<Self> {
            let fps = fps as i32;
            ffmpeg::init()?;
            let name = match video {
                Codec::Hevc | Codec::Hevc444 => "libx265",
                Codec::H264 => "libx264",
            };
            let pixel = if video == Codec::Hevc444 {
                ffmpeg::format::Pixel::YUV444P
            } else {
                ffmpeg::format::Pixel::YUV420P
            };
            let codec = ffmpeg::encoder::find_by_name(name)
                .with_context(|| format!("ffmpeg has no {name}"))?;
            let mut enc = ffmpeg::codec::context::Context::new_with_codec(codec)
                .encoder()
                .video()?;
            enc.set_width(w);
            enc.set_height(h);
            enc.set_format(pixel);
            enc.set_time_base((1, fps));
            enc.set_frame_rate(Some((fps, 1)));
            let mut opts = ffmpeg::Dictionary::new();
            opts.set("preset", "ultrafast");
            opts.set("tune", "zerolatency");
            if matches!(video, Codec::Hevc | Codec::Hevc444) {
                // Parameter sets on every keyframe, like the Mac sends them.
                opts.set("x265-params", "repeat-headers=1:log-level=error");
            }
            let inner = enc.open_with(opts)?;
            let frame = ffmpeg::frame::Video::new(pixel, w, h);
            Ok(Self {
                inner,
                frame,
                w: w as usize,
                h: h as usize,
            })
        }

        /// A diagonal gradient that scrolls, plus a bar that sweeps across.
        fn encode(&mut self, n: u64, keyframe: bool) -> anyhow::Result<Vec<(Vec<u8>, bool)>> {
            let t = n as usize;
            let (w, h) = (self.w, self.h);
            let stride = self.frame.stride(0);
            let y = self.frame.data_mut(0);
            for row in 0..h {
                for col in 0..w {
                    let bar = (col + w - (t * 8) % w) % w < 40;
                    y[row * stride + col] = if bar {
                        235
                    } else {
                        ((row + col + t * 4) % 200 + 16) as u8
                    };
                }
            }
            for plane in 1..3 {
                let value = if plane == 1 { (t % 256) as u8 } else { 128 };
                self.frame.data_mut(plane).fill(value);
            }
            self.frame.set_pts(Some(n as i64));
            self.frame.set_kind(if keyframe {
                ffmpeg::picture::Type::I
            } else {
                ffmpeg::picture::Type::None
            });
            self.inner.send_frame(&self.frame)?;
            let mut out = Vec::new();
            let mut packet = ffmpeg::Packet::empty();
            while self.inner.receive_packet(&mut packet).is_ok() {
                if let Some(data) = packet.data() {
                    out.push((data.to_vec(), packet.is_key()));
                }
            }
            Ok(out)
        }
    }
}
