//! Auroval client for Linux (Wayland / Hyprland).

/// Prints a line and keeps it in the session log (see `log`).
#[cfg(target_os = "linux")]
macro_rules! say {
    ($($t:tt)*) => {{
        let line = format!($($t)*);
        println!("{line}");
        crate::log::keep(&line);
    }};
}

/// Like [`say!`], on stderr.
#[cfg(target_os = "linux")]
macro_rules! warn {
    ($($t:tt)*) => {{
        let line = format!($($t)*);
        eprintln!("{line}");
        crate::log::keep(&line);
    }};
}

#[cfg(target_os = "linux")]
mod audio;
#[cfg(target_os = "linux")]
mod copies;
#[cfg(target_os = "linux")]
mod decoder;
#[cfg(target_os = "linux")]
mod discover;
#[cfg(target_os = "linux")]
mod drops;
#[cfg(target_os = "linux")]
mod dump;
#[cfg(target_os = "linux")]
mod frames;
#[cfg(target_os = "linux")]
mod input;
#[cfg(target_os = "linux")]
mod latency;
#[cfg(target_os = "linux")]
mod log;
#[cfg(target_os = "linux")]
mod mic;
#[cfg(target_os = "linux")]
mod net;
#[cfg(target_os = "linux")]
mod overlay;
#[cfg(target_os = "linux")]
mod pointer;
#[cfg(target_os = "linux")]
mod received;
#[cfg(target_os = "linux")]
mod sharpen;
#[cfg(target_os = "linux")]
mod window;

#[cfg(all(target_os = "linux", feature = "test-hooks"))]
mod testhooks;
#[cfg(target_os = "linux")]
mod transfer;
#[cfg(target_os = "linux")]
mod trust;

#[cfg(target_os = "linux")]
const USAGE: &str = "\
usage: auroval [HOST] [--no-clipboard] [--no-audio] [--no-mic] [--video FORMAT] [--host-key KEY]
               [--display fit|match]
       auroval pair [MAC] [--name NAME] [--code CODE]
       auroval hosts
       auroval unpair HOST

  HOST     a paired Mac, by name or address (default: $AUROVAL_HOST, or the
           only paired Mac). Found on the LAN even when its address changed.
           Any other address works too (a VPN): whichever paired Mac
           answers there, checked by its certificate.
           Text copied on either side can be pasted on the other while
           connected; --no-clipboard turns that off both ways. The Mac's
           sound plays here; --no-audio turns it off (the Mac then sends
           none). $AUROVAL_AUDIO_MS sets its buffer (default 30). This
           microphone goes to the Mac, as the input of its Auroval sound
           device (an installed host; pick it in calls); --no-mic keeps it
           here. Without libopus in ffmpeg it stays off. --video asks
           for a video format: hevc444 (sharpest), hevc (4:2:0, less data)
           or h264. Default: the best the GPU decodes, else h264.
           --host-key sets the key that releases (and grabs) keyboard and
           mouse: an SDL key name such as RightCtrl (default), RightAlt,
           ScrollLock, Pause or F13 (default: $AUROVAL_HOST_KEY).
           --display fit shows the Mac's whole display scaled to the window
           (default); --display match switches the Mac's display to the
           resolution that best fits the window, so small text stays sharp,
           and back when you disconnect. Changing the resolution rearranges
           windows and desktop icons on the Mac. Only in a logged-in session
           and with the installed host. D switches while input is local;
           the choice is remembered per Mac.
  pair     pair with a Mac: the only one found on the LAN, or MAC, its name
           as found on the LAN, an IP or a hostname (port defaults to 4500).
           First open pairing on the Mac: scripts/mac.zsh pair. It shows a
           code; type it here (or pass --code). --name stores the Mac under
           another name than its own.
  hosts    list the paired Macs, and other Macs found on the LAN
  unpair   forget a paired Mac";

#[cfg(target_os = "linux")]
enum Command {
    Connect {
        which: Option<String>,
        clipboard: bool,
        audio: bool,
        mic: bool,
        video: Option<auroval_proto::Codec>,
        host_key: Option<String>,
        display: Option<auroval_proto::DisplayMode>,
    },
    Pair {
        address: Option<String>,
        name: Option<String>,
        code: Option<String>,
    },
    Hosts,
    Unpair(String),
}

#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = parse(&args).and_then(|c| execute(c).map_err(|e| format!("{e:#}")));
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "linux")]
fn parse(args: &[String]) -> Result<Command, String> {
    let mut words = Vec::new();
    let (mut name, mut code) = (None, None);
    let mut no_clipboard = false;
    let mut no_audio = false;
    let mut no_mic = false;
    let mut video = None;
    let mut host_key = None;
    let mut display = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--name" => name = Some(it.next().ok_or("--name needs a value")?.clone()),
            "--code" => code = Some(it.next().ok_or("--code needs a value")?.clone()),
            "--no-clipboard" => no_clipboard = true,
            "--no-audio" => no_audio = true,
            "--no-mic" => no_mic = true,
            // On by default since 0.1.0-alpha.6; still accepted for a while.
            "--mic" => {}
            "--host-key" => {
                host_key = Some(it.next().ok_or("--host-key needs a key name")?.clone());
            }
            "--display" => {
                let name = it.next().ok_or("--display needs fit or match")?;
                display = Some(
                    auroval_proto::DisplayMode::parse(name)
                        .ok_or(format!("unknown display mode {name:?}: fit or match"))?,
                );
            }
            "--video" => {
                let name = it
                    .next()
                    .ok_or("--video needs a format: hevc444, hevc or h264")?;
                video = Some(decoder::parse_codec(name).ok_or(format!(
                    "unknown video format {name:?}: hevc444, hevc or h264"
                ))?);
            }
            "-h" | "--help" => return Err(USAGE.into()),
            "--version" => {
                println!(
                    "auroval {} (protocol v{})",
                    env!("CARGO_PKG_VERSION"),
                    auroval_proto::PROTOCOL_VERSION
                );
                let offered: Vec<String> =
                    decoder::codecs().iter().map(|c| c.to_string()).collect();
                let gpu = match decoder::gpu() {
                    Some(g) => format!("decoding on the GPU ({})", g.name()),
                    None => "decoding in software".into(),
                };
                println!("video: {} ({gpu})", offered.join(", "));
                std::process::exit(0);
            }
            a if a.starts_with('-') => return Err(format!("unknown option {a}\n\n{USAGE}")),
            a => words.push(a.to_string()),
        }
    }
    let extra = |w: &[String]| -> Result<(), String> {
        match w.first() {
            Some(a) => Err(format!("unexpected argument {a}\n\n{USAGE}")),
            None => Ok(()),
        }
    };
    let no_flags = |cmd: &str| -> Result<(), String> {
        if name.is_some() || code.is_some() {
            return Err(format!("--name and --code are for pair, not {cmd}"));
        }
        Ok(())
    };
    let not_connecting = |cmd: &str| -> Result<(), String> {
        if no_clipboard
            || no_audio
            || no_mic
            || video.is_some()
            || host_key.is_some()
            || display.is_some()
        {
            return Err(format!(
                "--no-clipboard, --no-audio, --no-mic, --video, --host-key and --display are \
                 for connecting, not {cmd}"
            ));
        }
        Ok(())
    };
    match words.split_first() {
        Some((w, rest)) if w == "pair" => {
            not_connecting("pair")?;
            let (address, rest) = match rest.split_first() {
                Some((a, rest)) => (Some(a.clone()), rest),
                None => (None, rest),
            };
            extra(rest)?;
            Ok(Command::Pair {
                address,
                name,
                code,
            })
        }
        Some((w, rest)) if w == "hosts" => {
            no_flags("hosts")?;
            not_connecting("hosts")?;
            extra(rest)?;
            Ok(Command::Hosts)
        }
        Some((w, rest)) if w == "unpair" => {
            no_flags("unpair")?;
            not_connecting("unpair")?;
            let (host, rest) = rest.split_first().ok_or(USAGE)?;
            extra(rest)?;
            Ok(Command::Unpair(host.clone()))
        }
        Some((host, rest)) => {
            no_flags("connecting")?;
            extra(rest)?;
            Ok(Command::Connect {
                which: Some(host.clone()),
                clipboard: !no_clipboard,
                audio: !no_audio,
                mic: !no_mic,
                video,
                host_key: host_key.clone(),
                display,
            })
        }
        None => {
            no_flags("connecting")?;
            let env = std::env::var("AUROVAL_HOST").ok().filter(|v| !v.is_empty());
            Ok(Command::Connect {
                which: env,
                clipboard: !no_clipboard,
                audio: !no_audio,
                mic: !no_mic,
                video,
                host_key: host_key.clone(),
                display,
            })
        }
    }
}

/// An IP (maybe with port) or a dotted hostname, not a Mac's name.
#[cfg(target_os = "linux")]
fn looks_like_address(s: &str) -> bool {
    s.parse::<std::net::SocketAddr>().is_ok()
        || s.parse::<std::net::IpAddr>().is_ok()
        || (!s.contains(' ') && (s.contains('.') || s.contains(':')))
}

/// How long `pair` and `hosts` listen for Macs on the LAN.
#[cfg(target_os = "linux")]
const LAN_LOOKUP: std::time::Duration = std::time::Duration::from_secs(2);

/// Where to pair: an IP as given, a Mac found on the LAN by name, the only
/// Mac found on the LAN, or (no luck on the LAN) the name as a hostname.
#[cfg(target_os = "linux")]
fn pair_target(given: Option<String>) -> anyhow::Result<String> {
    use anyhow::anyhow;
    if let Some(a) = &given
        && (a.parse::<std::net::SocketAddr>().is_ok() || a.parse::<std::net::IpAddr>().is_ok())
    {
        return Ok(a.clone());
    }
    let finder = match discover::Finder::start() {
        Ok(f) => f,
        Err(e) => {
            return given
                .ok_or_else(|| anyhow!("{e}; give the Mac's address: auroval pair ADDRESS"));
        }
    };
    let found = match &given {
        Some(name) => finder.collect(LAN_LOOKUP, |all| {
            all.iter().any(|f| f.name.eq_ignore_ascii_case(name))
        }),
        None => {
            eprintln!("looking for Macs on the LAN…");
            finder.collect(LAN_LOOKUP, |_| false)
        }
    };
    let pick = |f: &discover::Found| {
        println!("found {} on the LAN at {}", f.name, f.address);
        f.address.to_string()
    };
    match given {
        Some(name) => Ok(found
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(&name))
            .map(pick)
            .unwrap_or(name)),
        None => match found.as_slice() {
            [] => Err(anyhow!(
                "no Mac found on the LAN. Is the Auroval host installed and \
                 running there? Otherwise give its address: auroval pair ADDRESS"
            )),
            [one] => Ok(pick(one)),
            several => Err(anyhow!(
                "found several Macs on the LAN; say which: {}",
                several
                    .iter()
                    .map(|f| format!("{:?}", f.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        },
    }
}

#[cfg(target_os = "linux")]
fn execute(command: Command) -> anyhow::Result<()> {
    use anyhow::anyhow;

    let store = trust::Store::user().map_err(|e| anyhow!(e))?;
    match command {
        Command::Connect {
            which,
            clipboard,
            audio,
            mic,
            video,
            host_key,
            display,
        } => {
            if let Some(v) = video {
                decoder::prefer(v);
            }
            // The option wins over the environment.
            let key = host_key.or_else(|| {
                std::env::var("AUROVAL_HOST_KEY")
                    .ok()
                    .filter(|v| !v.is_empty())
            });
            if let Some(key) = key {
                input::set_host_key(input::parse_host_key(&key).map_err(|e| anyhow!(e))?);
            }
            let id = store.identity().map_err(|e| anyhow!(e))?;
            let host = match (store.find(which.as_deref()), which.as_deref()) {
                (Ok(host), _) => host,
                // An address it isn't remembered at (a VPN, another
                // network): whichever paired Mac answers there.
                (Err(_), Some(address)) if looks_like_address(address) => {
                    let paired = store.hosts().map_err(|e| anyhow!(e))?;
                    let host = net::identify(address, &id, &paired)?;
                    println!("{address} is {}", host.name);
                    host
                }
                (Err(e), _) => return Err(anyhow!(e)),
            };
            // The option wins, and is remembered like a switch in the window.
            if let Some(mode) = display {
                store
                    .set_display_mode(&host.fingerprint, mode)
                    .unwrap_or_else(|e| eprintln!("not remembering --display: {e}"));
            }
            let display = display
                .or_else(|| store.display_mode(&host.fingerprint))
                .unwrap_or_default();
            run(host, id, clipboard, audio, mic, display, &store)
        }
        Command::Pair {
            address,
            name,
            code,
        } => {
            let id = store.identity().map_err(|e| anyhow!(e))?;
            // Find the Mac before asking for the code: the code only lasts
            // two minutes.
            let address = pair_target(address)?;
            let code = match code {
                Some(c) => c,
                None => {
                    eprint!("Code shown on the Mac: ");
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line
                }
            };
            let code = auroval_proto::trust::normalize_code(&code);
            if code.len() != 6 {
                return Err(anyhow!("the code has 6 digits"));
            }
            let mut host = net::pair(&address, &code, &trust::client_name(), &id)?;
            if let Some(n) = name {
                host.name = n;
            }
            store.add(host.clone()).map_err(|e| anyhow!(e))?;
            println!(
                "Paired with {} ({}). Connect with: auroval {:?}",
                host.name,
                host.fingerprint.short(),
                host.name
            );
            Ok(())
        }
        Command::Hosts => {
            let hosts = store.hosts().map_err(|e| anyhow!(e))?;
            let found = match discover::Finder::start() {
                Ok(f) => f.collect(LAN_LOOKUP, |_| false),
                Err(e) => {
                    eprintln!("not looking on the LAN: {e}");
                    Vec::new()
                }
            };
            if hosts.is_empty() {
                println!("not paired with any host");
            }
            for h in &hosts {
                let lan = match found.iter().find(|f| f.fingerprint == h.fingerprint) {
                    Some(f) => format!(", on the LAN at {}", f.address),
                    None => String::new(),
                };
                println!(
                    "{}  {}  ({}{lan})",
                    h.fingerprint.short(),
                    h.name,
                    h.address
                );
            }
            let others: Vec<_> = found
                .iter()
                .filter(|f| hosts.iter().all(|h| h.fingerprint != f.fingerprint))
                .collect();
            if !others.is_empty() {
                println!("\nnot paired, on the LAN:");
                for f in others {
                    println!("{}  {}  ({})", f.fingerprint.short(), f.name, f.address);
                }
            }
            Ok(())
        }
        Command::Unpair(which) => {
            let gone = store.remove(&which).map_err(|e| anyhow!(e))?;
            if gone.is_empty() {
                return Err(anyhow!(
                    "not paired with {which:?}; `auroval hosts` lists them"
                ));
            }
            for h in gone {
                println!(
                    "forgot {} ({}). The Mac still lists this client until you unpair it there.",
                    h.name,
                    h.fingerprint.short()
                );
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
fn run(
    host: trust::Host,
    id: auroval_proto::trust::Identity,
    clipboard: bool,
    audio: bool,
    mic: bool,
    display: auroval_proto::DisplayMode,
    store: &trust::Store,
) -> anyhow::Result<()> {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    log::start();
    // Not offered when it can't be sent: the Mac would switch its input to
    // a silent Auroval device. A microphone that won't open later is
    // only logged (window.rs); the session goes on without it.
    let mic = mic
        && mic::OpusEncoder::new()
            .inspect_err(|e| warn!("no microphone: {e:#}"))
            .is_ok();
    say!("connecting to {} ({})…", host.name, host.address);
    let title = host.name.clone();
    // The Mac account remembered for this host prefills the login form; the
    // closure remembers it (never the password) when the user logs in (#72).
    let fingerprint = host.fingerprint;
    let login_account = store.remembered_account(&fingerprint);
    let link = net::connect(host, id, clipboard, audio, mic)?;
    if display != auroval_proto::DisplayMode::Fit {
        say!("display: {}", display.name());
    }
    let _ = link.display.send(display);
    let welcome = link.welcome.clone();
    say!(
        "connected: remote display {}x{} px, {}",
        welcome.width,
        welcome.height,
        welcome.codec
    );
    let codec = welcome.codec;

    // Decoder thread: every frame must be decoded (P-frames build on each
    // other), but only the newest picture needs to reach the screen.
    let (pictures_tx, pictures) = mpsc::sync_channel(2);
    // Frame accounting for the log (issue #109); the window adds its part.
    let frames_seen = std::sync::Arc::new(frames::Frames::default());
    let counted = frames_seen.clone();
    let keyframes = link.keyframe_requests.clone();
    let input = link.input.clone();
    let frames = link.frames;
    // Disconnects when the decode thread is done, decoder freed.
    let (decoded_tx, decoded) = mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("decode".into())
        .spawn(move || {
            let _decoded = decoded_tx;
            let mut decoder = match decoder::Decoder::new(codec) {
                Ok(d) => d,
                Err(e) => {
                    warn!("decoder: {e:#}");
                    return;
                }
            };
            let mut last_request = None::<Instant>;
            for (frame, mut timing) in frames {
                timing.pts = frame.pts_us as i64;
                counted.received(&frame.timing, timing.pts, timing.received);
                timing.decode_start = latency::now_us();
                let result = decoder.decode(&frame, timing, |p| {
                    counted.decoded(p.timing.decoded);
                    if let Err(mpsc::TrySendError::Full(_)) = pictures_tx.try_send(p) {
                        counted.queue_full();
                    }
                });
                if let Err(e) = result {
                    // Lost sync; ask for a keyframe, at most twice a second.
                    if last_request.is_none_or(|t| t.elapsed() > Duration::from_millis(500)) {
                        warn!("decode error ({e}), requesting keyframe");
                        let _ = keyframes.send(());
                        last_request = Some(Instant::now());
                    }
                }
            }
        })?;

    let shown = window::run(
        &welcome,
        &title,
        pictures,
        &frames_seen,
        input,
        window::LinkView {
            sync: &link.sync,
            login_window: &link.login_window,
            state: &link.state,
            last_heard: &link.last_heard,
            retry: link.retry.clone(),
            clipboard: link.clipboard,
            files: link.files,
            pointer: link.pointer,
            view: link.view,
            display: window::DisplayChoice {
                mode: display,
                send: link.display,
                remember: &|mode| {
                    if let Err(e) = store.set_display_mode(&fingerprint, mode) {
                        warn!("not remembering the display mode: {e}");
                    }
                },
            },
            audio: link.audio,
            mic: link.mic,
            login: link.login,
            login_account,
            remember_account: &|name| store.remember_account(&fingerprint, name),
        },
    );
    // Say goodbye, so the host knows we left on purpose (and locks the Mac
    // now) instead of waiting to see whether the link comes back.
    link.closer.close();
    // The link is closed, so the decode thread runs out of frames. Let it
    // free its decoder first: exiting tears down the CUDA driver, and a
    // decoder still using it then crashes the process (SIGSEGV).
    let _ = decoded.recv_timeout(Duration::from_secs(1));
    shown?;
    if let Some(reason) = link.ended.lock().unwrap().take()
        && !reason.is_empty()
    {
        warn!("{reason}");
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("the auroval client only runs on Linux");
    std::process::exit(1);
}
