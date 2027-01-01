//! The SDL3 window: shows the newest decoded picture, letterboxed to the
//! remote display's aspect ratio, with a small overlay for what the title
//! bar can't show on a tiling compositor: whether input is local, and the
//! connection state.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use auroval_proto::{
    ClipboardEcho, Credentials, DisplayMode, InputEvent, LoginResult, MAX_CLIPBOARD, Welcome,
};
use sdl3::clipboard::ClipboardUtil;
use sdl3::event::Event;
use sdl3::keyboard::Scancode;
use sdl3::mouse::{Cursor, SystemCursor};
use sdl3::pixels::{Color, PixelFormat};
use sdl3::render::{BlendMode, FRect, Texture, TextureCreator, WindowCanvas};
use sdl3::sys::render::SDL_RendererLogicalPresentation;
use sdl3::video::WindowContext;
use tokio::sync::mpsc::UnboundedSender;

use crate::decoder::{Layout, Picture};
use crate::frames::{Frames, Pacer, Present};
use crate::input::{Forwarder, host_key};
use crate::latency::{ClockSync, Stats, now_us};
use crate::net::State;
use crate::overlay::{
    Field, LoginForm, LoginStatus, Overlay, render_badge, render_card, render_login,
};
use crate::pointer::{Change, Pointer};

/// How long the "input → Mac" note shows after grabbing.
/// How long after the window opens a clipboard change is still what was
/// there before the session (see `settled` in [`run`]).
const CLIPBOARD_SETTLE: Duration = Duration::from_secs(3);
const TOAST: Duration = Duration::from_secs(2);

/// No frames or pongs for this long while connected: say so. Pongs come
/// four times a second, so this is a second without any answer.
const STALLED_US: i64 = 1_000_000;

/// The login form's state in the window, across frames (#72). The form is
/// live only at the login window; typing goes into its fields, not to the
/// Mac (which ignores it there anyway).
struct Login {
    host: String,
    remembered: Option<String>,
    /// `Some` while the form is on screen.
    form: Option<LoginForm>,
}

/// What a form keystroke asks the window to do.
enum FormAction {
    /// Nothing changed worth a redraw.
    Ignore,
    /// The form changed; redraw it.
    Redraw,
    /// Submit the account and password now.
    Submit,
}

impl Login {
    fn new(host: &str, remembered: Option<String>) -> Self {
        Self {
            host: host.to_string(),
            remembered,
            form: None,
        }
    }

    fn active(&self) -> bool {
        self.form.is_some()
    }

    /// Shows the form (once), prefilled with the remembered account.
    fn show(&mut self) {
        if self.form.is_none() {
            let account = self.remembered.clone().unwrap_or_default();
            // Start on the password when the account is already known.
            let focus = if account.is_empty() {
                Field::Account
            } else {
                Field::Password
            };
            self.form = Some(LoginForm {
                host: self.host.clone(),
                account,
                password: String::new(),
                focus,
                status: LoginStatus::Editing,
            });
        }
    }

    /// Hides the form and wipes anything typed.
    fn hide(&mut self) {
        if let Some(mut form) = self.form.take() {
            form.password.clear();
        }
    }

    /// The outcome the Mac reported.
    fn result(&mut self, result: LoginResult) {
        let Some(form) = &mut self.form else { return };
        match result {
            // The session will switch to the user; the form goes away then.
            LoginResult::Typed => form.status = LoginStatus::Submitting,
            other => {
                form.status = LoginStatus::Error(describe(&other));
                // Back to editing on the password, the usual thing to fix.
                form.focus = Field::Password;
            }
        }
    }

    /// Handles one SDL event while the form is up. Returns what to do.
    fn handle(&mut self, event: &Event) -> FormAction {
        let Some(form) = &mut self.form else {
            return FormAction::Ignore;
        };
        match event {
            Event::TextInput { text, .. } => {
                let field = match form.focus {
                    Field::Account => &mut form.account,
                    Field::Password => &mut form.password,
                };
                // Keep fields to what type 30 carries (63 bytes each).
                if field.len() + text.len() <= 63 {
                    field.push_str(text);
                }
                form.status = LoginStatus::Editing;
                FormAction::Redraw
            }
            Event::KeyDown {
                scancode: Some(sc), ..
            } => match sc {
                Scancode::Backspace => {
                    let field = match form.focus {
                        Field::Account => &mut form.account,
                        Field::Password => &mut form.password,
                    };
                    field.pop();
                    form.status = LoginStatus::Editing;
                    FormAction::Redraw
                }
                Scancode::Tab => {
                    form.focus = match form.focus {
                        Field::Account => Field::Password,
                        Field::Password => Field::Account,
                    };
                    FormAction::Redraw
                }
                Scancode::Return | Scancode::KpEnter => {
                    if form.account.is_empty() {
                        form.focus = Field::Account;
                        form.status = LoginStatus::Error("Type the Mac account name.".into());
                        FormAction::Redraw
                    } else {
                        form.status = LoginStatus::Submitting;
                        FormAction::Submit
                    }
                }
                Scancode::Escape => {
                    // Cancel a submit that's waiting; otherwise clear an error.
                    if !matches!(form.status, LoginStatus::Editing) {
                        form.status = LoginStatus::Editing;
                        FormAction::Redraw
                    } else {
                        FormAction::Ignore
                    }
                }
                _ => FormAction::Ignore,
            },
            _ => FormAction::Ignore,
        }
    }
}

/// A one-line message for a login outcome, shown in the form.
fn describe(result: &LoginResult) -> String {
    match result {
        LoginResult::Typed => "Logging in…".into(),
        LoginResult::NotAtLoginWindow => "The Mac isn't at the login window any more.".into(),
        LoginResult::ScreenSharingOff => {
            "Turn on Screen Sharing on the Mac (System Settings → General → Sharing).".into()
        }
        LoginResult::NoAccountLogin { .. } => {
            "This Mac's Screen Sharing doesn't allow logging in with an account.".into()
        }
        LoginResult::Refused => "The Mac rejected that account or password.".into(),
        LoginResult::TimedOut => "Screen Sharing on the Mac didn't answer. Try again.".into(),
        LoginResult::TooMany { retry_secs } => {
            format!("Too many attempts. Wait {retry_secs} s and try again.")
        }
        LoginResult::Unsupported(why) => format!("Can't log in this way: {why}"),
        LoginResult::Failed(why) => format!("Login failed: {why}"),
    }
}

/// What the window needs from the link.
pub struct LinkView<'a> {
    pub sync: &'a std::sync::Arc<ClockSync>,
    pub login_window: &'a AtomicBool,
    pub state: &'a Mutex<State>,
    pub last_heard: &'a AtomicI64,
    pub retry: UnboundedSender<()>,
    /// Clipboard sync: our copies out, the Mac's in. `None` when off.
    pub clipboard: Option<(UnboundedSender<String>, Receiver<String>)>,
    /// Files copied here, for the Mac. `None` without clipboard sync.
    pub files: Option<UnboundedSender<crate::copies::Outgoing>>,
    /// The Mac's pointer shape and moves.
    pub pointer: Receiver<auroval_proto::HostControl>,
    /// Our size in pixels, for the host to size the picture to.
    pub view: UnboundedSender<(u32, u32)>,
    pub display: DisplayChoice<'a>,
    /// The Mac's sound, when asked for.
    pub audio: Option<Receiver<auroval_proto::AudioPacket>>,
    /// Our microphone, for the Mac, when asked for and taken.
    pub mic: Option<tokio::sync::mpsc::Sender<auroval_proto::AudioPacket>>,
    /// Log in at the login window (#72): the account and password out, the
    /// outcome in.
    pub login: (UnboundedSender<Credentials>, Receiver<LoginResult>),
    /// The account name remembered for this host, to prefill the form.
    pub login_account: Option<String>,
    /// Remembers the account name for this host (never the password).
    pub remember_account: &'a dyn Fn(&str),
}

/// Fit or match (#111): D switches while input is local.
pub struct DisplayChoice<'a> {
    /// What the session starts with.
    pub mode: DisplayMode,
    /// To the host.
    pub send: UnboundedSender<DisplayMode>,
    /// Keeps the choice for this host.
    pub remember: &'a dyn Fn(DisplayMode),
}

/// Also the Flatpak ID and the name of the desktop file.
pub const APP_ID: &str = "nl.stormlantern.Auroval";

pub fn run(
    welcome: &Welcome,
    host: &str,
    pictures: Receiver<Picture>,
    frames: &Frames,
    input: UnboundedSender<InputEvent>,
    link: LinkView<'_>,
) -> anyhow::Result<()> {
    // The Wayland app ID: ties the window to its desktop entry and icon.
    sdl3::hint::set("SDL_APP_ID", APP_ID);
    let present = Present::from_env();
    present.set_hints();
    let sdl = sdl3::init().map_err(|e| anyhow!("SDL: {e}"))?;
    let video = sdl.video().map_err(|e| anyhow!("SDL video: {e}"))?;
    // No sound output is no reason to go without the picture.
    let player = link.audio.and_then(|packets| {
        crate::audio::Player::start(&sdl, packets, crate::audio::target_ms(), link.sync.clone())
            .inspect_err(|e| warn!("no sound: {e:#}"))
            .ok()
    });
    // Only the test hooks look at it; it plays as long as it lives.
    #[cfg(not(feature = "test-hooks"))]
    let _player = player;
    // Records as long as it lives; no microphone is no reason to stop.
    let _recorder = link.mic.and_then(|out| {
        crate::mic::Recorder::start(&sdl, out)
            .inspect_err(|e| warn!("no microphone: {e:#}"))
            .ok()
    });
    let (w, h) = (welcome.width, welcome.height);
    let title = format!("Auroval — {host}");
    let window = video
        .window(&title, (w / 2).max(320), (h / 2).max(200))
        .resizable()
        .high_pixel_density()
        .build()
        .context("creating window")?;
    let mut canvas = window.into_canvas();
    // SAFETY: the renderer is alive for as long as `canvas`; SDL owns the name.
    let renderer = unsafe {
        let name = sdl3::sys::render::SDL_GetRendererName(canvas.raw());
        (!name.is_null()).then(|| {
            std::ffi::CStr::from_ptr(name)
                .to_string_lossy()
                .into_owned()
        })
    };
    let renderer = renderer.unwrap_or_else(|| "?".into());
    // SAFETY: as above.
    let vsync_on =
        present.vsync() && unsafe { sdl3::sys::render::SDL_SetRenderVSync(canvas.raw(), 1) };
    let present = if present.vsync() && !vsync_on {
        warn!("no vsync ({})", sdl3::get_error());
        Present::Latest
    } else {
        present
    };
    say!("{} (renderer {renderer})", present.describe());
    let mut pacer = Pacer::new(present);
    if let Some(hz) = canvas
        .window()
        .get_display()
        .ok()
        .and_then(|d| d.get_mode().ok())
        .map(|m| m.refresh_rate)
        .filter(|&hz| hz > 1.0)
    {
        frames.set_refresh_us((1e6 / f64::from(hz)) as i64);
    }
    canvas
        .set_logical_size(w, h, SDL_RendererLogicalPresentation::LETTERBOX)
        .map_err(|e| anyhow!("logical size: {e}"))?;
    let creator = canvas.texture_creator();
    // Tell the decoder whether it may skip the BGRA conversion. Done before
    // the first picture can arrive, so 4:4:4 never converts needlessly.
    let planar_444 = renderer_takes_planar_444(&creator);
    crate::decoder::set_planar_444(planar_444);
    // Worth a line of its own: it is the difference between 4:4:4 costing
    // the CPU nothing and costing it more than the decode did, and a client
    // that falls back quietly is a client nobody can tell is slow.
    say!(
        "4:4:4 pictures {}",
        if planar_444 {
            "go to the GPU as three planes"
        } else {
            "are converted to BGRA here (this SDL has no 4:4:4 texture)"
        }
    );
    // The decoder's layout; the texture follows when it changes.
    let mut layout = Layout::I420;
    let mut texture = creator
        .create_texture_streaming(texture_format(layout), w, h)
        .context("creating texture")?;
    let mut size = (w, h);
    let mut events = sdl.event_pump().map_err(|e| anyhow!("SDL events: {e}"))?;
    let mut forwarder = Forwarder::new(input);
    let mouse = sdl.mouse();
    let clipboard = video.clipboard();
    let mut echo = ClipboardEcho::default();
    // What's on our clipboard already stays here: only copies made during
    // the session go to the Mac.
    if link.clipboard.is_some()
        && let Ok(text) = clipboard.clipboard_text()
    {
        echo.noted(&text);
    }
    let mut copies = crate::copies::CopyEcho::default();
    let mut drops = crate::drops::Drops::default();
    let mut dropped: Vec<crate::drops::Step> = Vec::new();
    if link.files.is_some() {
        copies.noted(crate::copies::on_clipboard());
    }
    // The folder for the Mac's copies, while the window is open.
    let _received = link.files.is_some().then(crate::received::Session::start);
    // On Wayland the clipboard only reaches a window with focus: what's on
    // it already shows up as a change once ours gets focus. Changes this
    // soon after the start are that, not copies made in the session.
    let settled = Instant::now() + CLIPBOARD_SETTLE;
    let default_cursor = Cursor::from_system(SystemCursor::Arrow).ok();
    let mut pointer = Pointer::default();
    // Grabbed: compositor shortcuts (Super+…) go to the Mac, and the pointer
    // is the Mac's: drawn here in its shape when the Mac sends one, hidden
    // when it's in the video. Released: our normal cursor. SDL shows the
    // normal one outside the window either way.
    let apply_grab = |canvas: &mut WindowCanvas, grabbed: bool, pointer: &mut Pointer, picture| {
        canvas.window_mut().set_keyboard_grab(grabbed);
        let window = canvas.window();
        let (_, scale) = crate::pointer::place(0.0, 0.0, window.size(), picture);
        match pointer.cursor(scale, window.pixel_density()) {
            Some(c) if grabbed => {
                c.set();
                mouse.show_cursor(true);
            }
            _ => {
                if let Some(c) = &default_cursor {
                    c.set();
                }
                mouse.show_cursor(!grabbed);
            }
        }
    };
    apply_grab(&mut canvas, true, &mut pointer, (w, h));
    // What the pointer was last sized for: the window and the picture.
    let mut shaped_for = (canvas.window().size(), (w, h));
    // Our size in pixels as last told to the host, and a new one waiting to
    // settle (a window being dragged changes size many times).
    let mut view_sent: Option<(u32, u32)> = None;
    let mut view_new: Option<((u32, u32), Instant)> = None;
    #[cfg(feature = "test-hooks")]
    let hooks = crate::testhooks::Hooks::start();

    let mut display_mode = link.display.mode;
    let mut fps = 0.0;
    let mut at_login = link.login_window.load(Ordering::Relaxed);
    let mut state = State::Connected;
    // The login form at the login window (#72), and SDL text input, which
    // is on only while the form is up.
    let mut login = Login::new(host, link.login_account.clone());
    let text_input = video.text_input();
    let mut text_input_on = false;
    // The grab before the connection dropped, to restore it afterwards.
    let mut grab_before_loss = true;
    let mut toast_until = Some(Instant::now() + TOAST);
    let mut drawn: Option<Overlay> = None;
    let mut overlay_cache: OverlayCache = None;
    let mut last_draw = Instant::now();
    let mut have_picture = false;
    set_title(&mut canvas, &title, fps, true, at_login, &state);

    let mut latency = Stats::default();
    let mut shown = 0u32;
    let mut second = Instant::now();
    loop {
        // Connection state first: losing it releases the grab at once, so a
        // dead window never keeps Hyprland's shortcuts.
        let now_state = link.state.lock().unwrap().clone();
        if now_state != state {
            let was_connected = state == State::Connected;
            let connected = now_state == State::Connected;
            if was_connected && !connected {
                grab_before_loss = forwarder.grabbed();
                forwarder.release_keys();
                if forwarder.grabbed() {
                    forwarder.set_grabbed(false);
                    apply_grab(&mut canvas, false, &mut pointer, (w, h));
                }
            } else if connected && !was_connected && grab_before_loss {
                forwarder.set_grabbed(true);
                apply_grab(&mut canvas, true, &mut pointer, (w, h));
                toast_until = Some(Instant::now() + TOAST);
            }
            state = now_state;
            set_title(
                &mut canvas,
                &title,
                fps,
                forwarder.grabbed(),
                at_login,
                &state,
            );
        }
        let connected = state == State::Connected;

        #[allow(unused_mut)]
        let mut batch: Vec<Event> = crate::drops::poll(&mut events, &mut drops, &mut dropped);
        // Test commands: input joins the real events; snapshot and state
        // are answered after the next draw.
        #[cfg(feature = "test-hooks")]
        let mut after_draw: Vec<crate::testhooks::Request> = Vec::new();
        #[cfg(feature = "test-hooks")]
        if let Some(h) = &hooks {
            let id = canvas.window().id();
            for (command, reply) in h.pending() {
                match crate::testhooks::event(&command, id) {
                    Some(e) => {
                        batch.push(e);
                        let _ = reply.send("ok".into());
                    }
                    None => after_draw.push((command, reply)),
                }
            }
        }
        for event in batch {
            match event {
                Event::Quit { .. } => {
                    forwarder.release_keys();
                    return Ok(());
                }
                Event::ClipboardUpdate { .. } if Instant::now() < settled => {
                    if link.clipboard.is_some()
                        && let Ok(text) = clipboard.clipboard_text()
                    {
                        echo.noted(&text);
                    }
                    if link.files.is_some() {
                        copies.noted(crate::copies::on_clipboard());
                    }
                }
                Event::ClipboardUpdate { .. } => {
                    if let Some((out, _)) = &link.clipboard {
                        copied_here(&clipboard, &mut echo, out);
                    }
                    // Files: a file manager's copy has no text.
                    if let Some(out) = &link.files
                        && !clipboard.has_clipboard_text()
                        && let Some(copy) = crate::copies::on_clipboard()
                        && copies.is_new(&copy)
                    {
                        let _ = out.send(crate::copies::Outgoing::Copy(copy));
                    }
                }
                // While disconnected the window is ours: Esc quits, Enter
                // retries now.
                Event::KeyDown {
                    scancode: Some(sc), ..
                } if !connected => match sc {
                    Scancode::Escape => return Ok(()),
                    Scancode::Return | Scancode::KpEnter => {
                        let _ = link.retry.send(());
                    }
                    _ => {}
                },
                _ if !connected => {}
                // At the login window the form takes the keyboard; nothing
                // goes to the Mac as input (it ignores it there anyway).
                _ if login.active() => {
                    if let FormAction::Submit = login.handle(&event)
                        && let Some(form) = &login.form
                    {
                        (link.remember_account)(&form.account);
                        let _ = link.login.0.send(Credentials {
                            account: form.account.clone(),
                            password: form.password.clone(),
                        });
                    }
                }
                // Input is local: Y or N answers whether to send a big
                // copy, Esc cancels one on its way.
                Event::KeyDown {
                    scancode: Some(sc @ (Scancode::Y | Scancode::N)),
                    repeat: false,
                    ..
                } if !forwarder.grabbed() && crate::transfer::asking() => {
                    crate::transfer::answer(sc == Scancode::Y);
                }
                Event::KeyDown {
                    scancode: Some(Scancode::Escape),
                    repeat: false,
                    ..
                } if !forwarder.grabbed() && crate::transfer::shown() => {
                    say!("files: cancelled");
                    crate::transfer::cancel();
                }
                // Input is local: D switches between fit and match.
                Event::KeyDown {
                    scancode: Some(Scancode::D),
                    repeat: false,
                    ..
                } if !forwarder.grabbed() => {
                    display_mode = match display_mode {
                        DisplayMode::Fit => DisplayMode::Match,
                        DisplayMode::Match => DisplayMode::Fit,
                    };
                    say!("display: {}", display_mode.name());
                    let _ = link.display.send.send(display_mode);
                    (link.display.remember)(display_mode);
                }
                _ => {
                    if let Some(grabbed) = forwarder.handle(&event, &canvas, size) {
                        apply_grab(&mut canvas, grabbed, &mut pointer, (w, h));
                        if grabbed {
                            toast_until = Some(Instant::now() + TOAST);
                        }
                        set_title(&mut canvas, &title, fps, grabbed, at_login, &state);
                    }
                }
            }
        }
        // Files dragged over the window and dropped on it (F10). A drop is
        // the user's own doing: no echo check, but clipboard sync must be
        // on, as for copies.
        for step in dropped.drain(..) {
            match step {
                crate::drops::Step::Over(x, y) if connected => {
                    if let Some(at) = crate::input::to_picture(&canvas, size, x, y) {
                        forwarder.drag_over(at);
                    }
                }
                crate::drops::Step::Over(..) => {}
                crate::drops::Step::Dropped { paths, at: (x, y) } => {
                    let at = crate::input::to_picture(&canvas, size, x, y);
                    match (&link.files, at) {
                        _ if !connected => crate::copies::not_dropped("not connected to the Mac"),
                        (None, _) => crate::copies::not_dropped(
                            "clipboard sync is off for this session, and drops need it",
                        ),
                        (_, None) => crate::copies::not_dropped("dropped beside the Mac's screen"),
                        (Some(out), Some(at)) => {
                            let _ = out.send(crate::copies::Outgoing::Drop { paths, at });
                        }
                    }
                }
            }
        }
        // Tell the host our size, so it sends pictures that fit: right away
        // the first time, after 250 ms without change later. The whole
        // window, not the letterboxed picture in it (`output_size` with a
        // logical size): match needs the window's own aspect ratio.
        let px = canvas.window().size_in_pixels();
        if Some(px) != view_sent {
            match view_new {
                Some((p, _)) if p == px => {}
                _ => view_new = Some((px, Instant::now())),
            }
            if let Some((p, since)) = view_new
                && (view_sent.is_none() || since.elapsed() >= Duration::from_millis(250))
            {
                let _ = link.view.send(p);
                view_sent = Some(p);
                view_new = None;
            }
        }
        // The Mac's pointer: a new shape, or the Mac moved it.
        let mut reshape = (canvas.window().size(), size) != shaped_for;
        while let Ok(msg) = link.pointer.try_recv() {
            match pointer.handle(msg) {
                Change::Shape => reshape = true,
                Change::MoveTo(x, y) if forwarder.grabbed() && pointer.local() => {
                    let ((wx, wy), _) = crate::pointer::place(x, y, canvas.window().size(), size);
                    mouse.warp_mouse_in_window(canvas.window(), wx, wy);
                }
                _ => {}
            }
        }
        if reshape {
            shaped_for = (canvas.window().size(), size);
            apply_grab(&mut canvas, forwarder.grabbed(), &mut pointer, (w, h));
        }
        if let Some((_, from_mac)) = &link.clipboard {
            while let Ok(text) = from_mac.try_recv() {
                copied_on_mac(&clipboard, &mut echo, &text);
            }
        }
        // Files the Mac copied, complete: on our clipboard, and noted so
        // they don't go back.
        if link.files.is_some()
            && let Some(paths) = crate::received::take_ready()
        {
            match crate::received::put_on_clipboard(&paths) {
                Ok(_) => copies.noted(crate::copies::on_clipboard()),
                Err(e) => warn!("files: can't put the Mac's copy on the clipboard: {e:#}"),
            }
        }
        if link.login_window.load(Ordering::Relaxed) != at_login {
            at_login = !at_login;
            set_title(
                &mut canvas,
                &title,
                fps,
                forwarder.grabbed(),
                at_login,
                &state,
            );
        }
        // Outcomes of login attempts from the Mac.
        while let Ok(result) = link.login.1.try_recv() {
            login.result(result);
        }
        // The form is up only at the login window while connected; SDL text
        // input follows it, so the fields get TextInput events.
        if connected && at_login {
            login.show();
        } else {
            login.hide();
        }
        if login.active() != text_input_on {
            text_input_on = login.active();
            if text_input_on {
                text_input.start(canvas.window());
            } else {
                text_input.stop(canvas.window());
            }
        }

        // Wait for a picture only when none is waiting already.
        if pacer.is_empty() {
            match pictures.recv_timeout(Duration::from_millis(10)) {
                Ok(p) => pacer.push(p),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    say!("connection closed");
                    return Ok(());
                }
            }
        }
        // A closed channel shows up at the wait above.
        while let Ok(p) = pictures.try_recv() {
            pacer.push(p);
        }
        let (picture, dropped) = pacer.next();
        frames.replaced(dropped);
        if let Some(picture) = &picture {
            if size != (picture.width, picture.height) || layout != picture.layout {
                if size != (picture.width, picture.height) {
                    size = (picture.width, picture.height);
                    canvas
                        .set_logical_size(
                            size.0,
                            size.1,
                            SDL_RendererLogicalPresentation::LETTERBOX,
                        )
                        .map_err(|e| anyhow!("logical size: {e}"))?;
                }
                layout = picture.layout;
                texture = creator
                    .create_texture_streaming(texture_format(layout), size.0, size.1)
                    .context("resizing texture")?;
            }
            match picture.layout {
                Layout::I420 => texture
                    .update_yuv(
                        None,
                        &picture.planes[0],
                        picture.strides[0],
                        &picture.planes[1],
                        picture.strides[1],
                        &picture.planes[2],
                        picture.strides[2],
                    )
                    .context("uploading picture")?,
                Layout::Bgra => texture
                    .update(None, &picture.planes[0], picture.strides[0])
                    .context("uploading picture")?,
                // Same SDL call as I420, but not through the sdl3 crate:
                // its `update_yuv` checks the plane lengths itself and the
                // check is hardcoded to 4:2:0 geometry, so it rejects
                // full-size chroma ("The u plane is wrong length") before
                // SDL ever sees it. SDL itself reads the plane sizes from
                // the texture's own format and is happy.
                Layout::I444 => {
                    let ok = unsafe {
                        sdl3::sys::render::SDL_UpdateYUVTexture(
                            texture.raw(),
                            std::ptr::null(),
                            picture.planes[0].as_ptr(),
                            picture.strides[0] as i32,
                            picture.planes[1].as_ptr(),
                            picture.strides[1] as i32,
                            picture.planes[2].as_ptr(),
                            picture.strides[2] as i32,
                        )
                    };
                    if !ok {
                        return Err(anyhow!("uploading picture: {}", sdl3::get_error()));
                    }
                }
                // The sdl3 crate has no wrapper for this one.
                Layout::Nv12 => {
                    let ok = unsafe {
                        sdl3::sys::render::SDL_UpdateNVTexture(
                            texture.raw(),
                            std::ptr::null(),
                            picture.planes[0].as_ptr(),
                            picture.strides[0] as i32,
                            picture.planes[1].as_ptr(),
                            picture.strides[1] as i32,
                        )
                    };
                    if !ok {
                        return Err(anyhow!("uploading picture: {}", sdl3::get_error()));
                    }
                }
            }
            have_picture = true;
        }

        if toast_until.is_some_and(|t| Instant::now() >= t) {
            toast_until = None;
        }
        let quiet_us = now_us() - link.last_heard.load(Ordering::Relaxed);
        let stalled = (connected && quiet_us > STALLED_US).then_some(quiet_us as u64 / 1_000_000);
        let mut overlay = Overlay::new(
            &state,
            host,
            &host_key().name,
            forwarder.grabbed(),
            toast_until.is_some(),
            stalled,
            at_login,
            login.form.clone(),
        );
        overlay.offer_display(display_mode);
        if connected && let Some(badge) = crate::copies::notice() {
            overlay.badges.insert(0, badge);
        }
        if connected {
            let transfers = crate::transfer::badges(&host_key().name, forwarder.grabbed());
            overlay.badges.splice(0..0, transfers);
        }
        // Redraw on a new picture, or when the overlay changed; while it
        // shows something that counts, a few times a second is plenty.
        let changed = drawn.as_ref() != Some(&overlay);
        #[cfg(feature = "test-hooks")]
        let changed = changed || !after_draw.is_empty();
        if picture.is_some() || changed {
            canvas.set_draw_color(Color::RGB(0, 0, 0));
            canvas.clear();
            if have_picture {
                canvas
                    .copy(&texture, None, None)
                    .map_err(|e| anyhow!("drawing: {e}"))?;
            }
            draw_overlay(&mut canvas, &creator, &overlay, &mut overlay_cache, size)?;
            #[cfg(feature = "test-hooks")]
            for (command, reply) in after_draw.drain(..) {
                let answer = match command {
                    crate::testhooks::Command::Snapshot(path) => {
                        canvas
                            .set_logical_size(0, 0, SDL_RendererLogicalPresentation::DISABLED)
                            .map_err(|e| anyhow!("snapshot: {e}"))?;
                        let result = crate::testhooks::snapshot(&canvas, &path);
                        canvas
                            .set_logical_size(
                                size.0,
                                size.1,
                                SDL_RendererLogicalPresentation::LETTERBOX,
                            )
                            .map_err(|e| anyhow!("snapshot: {e}"))?;
                        match result {
                            Ok((w, h)) => format!("ok {w}x{h}"),
                            Err(e) => format!("error: {e}"),
                        }
                    }
                    crate::testhooks::Command::State => state_json(
                        &state,
                        forwarder.grabbed(),
                        at_login,
                        &overlay,
                        canvas.window().size_in_pixels(),
                        pointer.local(),
                        size,
                        player.as_ref().map(|p| &*p.stats),
                    ),
                    // As if another app copied: set it, then the same path
                    // as a clipboard change.
                    crate::testhooks::Command::Copy(text) => {
                        match clipboard.set_clipboard_text(&text) {
                            Ok(()) => {
                                if let Some((out, _)) = &link.clipboard {
                                    copied_here(&clipboard, &mut echo, out);
                                }
                                "ok".into()
                            }
                            Err(e) => format!("error: {e}"),
                        }
                    }
                    crate::testhooks::Command::Resize(rw, rh) => {
                        match canvas.window_mut().set_size(rw, rh) {
                            Ok(()) => "ok".into(),
                            Err(e) => format!("error: {e}"),
                        }
                    }
                    crate::testhooks::Command::Paste => match clipboard.clipboard_text() {
                        Ok(text) => format!("ok {}", crate::testhooks::json_str(&text)),
                        Err(e) => format!("error: {e}"),
                    },
                    _ => "ok".into(),
                };
                let _ = reply.send(answer);
            }
            let before = now_us();
            canvas.present();
            if picture.is_some() {
                let took = now_us() - before;
                frames.present_took(took);
                pacer.presented(took, frames.refresh_us());
            }
            drawn = Some(overlay);
            last_draw = Instant::now();
        } else if last_draw.elapsed() > Duration::from_secs(1) {
            drawn = None; // keeps the window fresh after e.g. a resize
        }

        if let Some(picture) = picture {
            let timing = crate::latency::Timing {
                presented: now_us(),
                ..picture.timing
            };
            for line in frames.shown(&timing) {
                say!("{line}");
            }
            latency.shown(timing, link.sync);
            shown += 1;
        }
        if second.elapsed() >= Duration::from_secs(1) {
            fps = f64::from(shown) / second.elapsed().as_secs_f64();
            set_title(
                &mut canvas,
                &title,
                fps,
                forwarder.grabbed(),
                at_login,
                &state,
            );
            if shown > 0 {
                say!("  {fps:.0} fps shown");
            }
            shown = 0;
            second = Instant::now();
        }
    }
}

/// Share of the Mac's screen height, from the bottom, kept clear for the
/// Dock when the notes have to go over the picture.
const DOCK_ZONE: f32 = 0.12;

/// Where the letterboxed picture sits in a `(w, h)` window: x, y, width,
/// height.
fn picture_rect((w, h): (f32, f32), (lw, lh): (u32, u32)) -> (f32, f32, f32, f32) {
    let s = (w / lw as f32).min(h / lh as f32);
    let (pw, ph) = (lw as f32 * s, lh as f32 * s);
    ((w - pw) / 2.0, (h - ph) / 2.0, pw, ph)
}

/// Bottom-left anchor (x, bottom edge) for the badges, `inset` from the
/// edges: in the black bar below or beside the picture when it's big
/// enough, so they cover nothing of the Mac's screen; otherwise in the
/// picture's left edge, just above the Dock (top corners hold the menu bar).
fn badges_anchor(
    (_w, h): (f32, f32),
    (px, py, _pw, ph): (f32, f32, f32, f32),
    width: f32,
    height: f32,
    inset: f32,
) -> (f32, f32) {
    let below = h - (py + ph);
    if below >= height + 2.0 * inset || px >= width + 2.0 * inset {
        (inset, h - inset)
    } else {
        // Above the Dock, which fills the bottom ~8% of the Mac's screen and
        // on a full Dock reaches nearly to the left edge.
        (px + inset, py + ph * (1.0 - DOCK_ZONE))
    }
}

/// The overlay's images as textures, kept while the overlay, the scale and
/// the window size stay the same.
type OverlayCache<'a> = Option<(Overlay, u32, (u32, u32), Vec<(Texture<'a>, f32, f32)>)>;

/// Draws `overlay` over the picture, in window pixels: the dimmed picture,
/// a centred card, badges at the bottom left. `logical` is the picture size.
fn draw_overlay<'a>(
    canvas: &mut WindowCanvas,
    creator: &'a TextureCreator<WindowContext>,
    overlay: &Overlay,
    cache: &mut OverlayCache<'a>,
    logical: (u32, u32),
) -> anyhow::Result<()> {
    if overlay.is_empty() {
        return Ok(());
    }
    canvas
        .set_logical_size(0, 0, SDL_RendererLogicalPresentation::DISABLED)
        .map_err(|e| anyhow!("overlay: {e}"))?;
    let (pw, ph) = canvas.output_size().map_err(|e| anyhow!("overlay: {e}"))?;
    let (w, h) = (pw as f32, ph as f32);
    // Pixels per point: text keeps its physical size whatever the picture.
    let s = canvas.window().display_scale().max(0.5);
    canvas.set_blend_mode(BlendMode::Blend);
    if overlay.dim {
        canvas.set_draw_color(Color::RGBA(0, 0, 0, 170));
        canvas
            .fill_rect(FRect::new(0.0, 0.0, w, h))
            .map_err(|e| anyhow!("overlay: {e}"))?;
    }
    let fresh = matches!(cache, Some((o, sb, size, _)) if o == overlay && *sb == s.to_bits() && *size == (pw, ph));
    if !fresh {
        let mut images = Vec::new();
        if let Some(card) = &overlay.card {
            images.push(render_card(card, s, w * 0.92));
        }
        if let Some(form) = &overlay.login {
            images.push(render_login(form, s, w * 0.92));
        }
        for badge in &overlay.badges {
            images.push(render_badge(badge, s, w - 32.0 * s));
        }
        let mut textures = Vec::new();
        for img in images {
            let mut tex = creator
                .create_texture_static(PixelFormat::RGBA32, img.width, img.height)
                .map_err(|e| anyhow!("overlay: {e}"))?;
            tex.update(None, &img.rgba, img.width as usize * 4)
                .map_err(|e| anyhow!("overlay: {e}"))?;
            tex.set_blend_mode(BlendMode::Blend);
            textures.push((tex, img.width as f32, img.height as f32));
        }
        *cache = Some((overlay.clone(), s.to_bits(), (pw, ph), textures));
    }
    let Some((_, _, _, textures)) = cache.as_ref() else {
        return Ok(());
    };
    let mut items = textures.iter();
    // The card and the login form are both centred (never both at once).
    for present in [overlay.card.is_some(), overlay.login.is_some()] {
        if present && let Some((tex, tw, th)) = items.next() {
            let dst = FRect::new(((w - tw) / 2.0).round(), ((h - th) / 2.0).round(), *tw, *th);
            canvas
                .copy(tex, None, dst)
                .map_err(|e| anyhow!("overlay: {e}"))?;
        }
    }
    let badges: Vec<_> = items.collect();
    if !badges.is_empty() {
        let gap = 8.0 * s;
        let widest = badges.iter().map(|b| b.1).fold(0.0, f32::max);
        let total: f32 = badges.iter().map(|b| b.2).sum::<f32>() + gap * (badges.len() - 1) as f32;
        let (x, bottom) = badges_anchor(
            (w, h),
            picture_rect((w, h), logical),
            widest,
            total,
            16.0 * s,
        );
        let mut y = bottom - total;
        for (tex, tw, th) in badges {
            let dst = FRect::new(x.round(), y.round(), *tw, *th);
            canvas
                .copy(tex, None, dst)
                .map_err(|e| anyhow!("overlay: {e}"))?;
            y += th + gap;
        }
    }
    canvas.set_blend_mode(BlendMode::None);
    canvas
        .set_logical_size(
            logical.0,
            logical.1,
            SDL_RendererLogicalPresentation::LETTERBOX,
        )
        .map_err(|e| anyhow!("overlay: {e}"))?;
    Ok(())
}

/// `SDL_PIXELFORMAT_I444`: three full-size planes, Y then U then V.
///
/// sdl3-sys doesn't name it, because it generates its bindings from released
/// SDL and this format is only on their main branch (added June 2026 as
/// `P408`, renamed that September, documented "since SDL 3.6.0"). The value
/// is its FourCC, 'I','4','4','4' little-endian, and a pixel format in SDL
/// is just that number — so naming it here costs nothing and is forward
/// compatible: when sdl3-sys does carry the constant, it will be this one.
const I444: i64 = 0x3434_3449;

/// The SDL texture format for a picture layout.
fn texture_format(layout: Layout) -> PixelFormat {
    match layout {
        Layout::I420 => PixelFormat::IYUV,
        Layout::Nv12 => PixelFormat::NV12,
        Layout::I444 => PixelFormat::from(I444),
        Layout::Bgra => PixelFormat::ARGB8888,
    }
}

/// Whether this renderer can hold a planar 4:4:4 texture, asked by making a
/// small one and seeing whether SDL agrees.
///
/// On an SDL without the format this fails — "Unsupported YUV format" — and
/// creates nothing, which is exactly the answer we want and the reason this
/// is a probe rather than a version check. The texture is dropped at once;
/// 2x2 is enough, since what fails is the format, not the size.
fn renderer_takes_planar_444(creator: &TextureCreator<WindowContext>) -> bool {
    creator
        .create_texture_streaming(PixelFormat::from(I444), 2, 2)
        .is_ok()
}

/// Our clipboard changed: send the text to the Mac if it's a new copy. The
/// content is never logged, only its size.
fn copied_here(clipboard: &ClipboardUtil, echo: &mut ClipboardEcho, out: &UnboundedSender<String>) {
    if !clipboard.has_clipboard_text() {
        return; // an image, or files (crate::copies)
    }
    let Ok(text) = clipboard.clipboard_text() else {
        return;
    };
    // SDL reports our own changes too; those, and repeats, stop here.
    if !echo.is_new(&text) {
        return;
    }
    if text.len() > MAX_CLIPBOARD {
        say!(
            "clipboard: skipped a copy of {} bytes (over {MAX_CLIPBOARD} bytes)",
            text.len()
        );
        return;
    }
    say!("clipboard → Mac ({} bytes)", text.len());
    let _ = out.send(text);
}

/// The Mac copied `text`: put it on our clipboard, so it pastes here.
fn copied_on_mac(clipboard: &ClipboardUtil, echo: &mut ClipboardEcho, text: &str) {
    if text.contains('\0') {
        say!("clipboard: skipped text from the Mac with a NUL byte in it");
        return;
    }
    echo.noted(text);
    match clipboard.set_clipboard_text(text) {
        Ok(()) => say!("clipboard ← Mac ({} bytes)", text.len()),
        Err(e) => warn!("clipboard: {e}"),
    }
}

/// The window's state as one line of JSON, for the test hooks.
#[cfg(feature = "test-hooks")]
#[expect(clippy::too_many_arguments)]
fn state_json(
    state: &State,
    grabbed: bool,
    at_login: bool,
    overlay: &Overlay,
    (w, h): (u32, u32),
    pointer_local: bool,
    (pw, ph): (u32, u32),
    audio: Option<&crate::audio::Stats>,
) -> String {
    use crate::testhooks::json_str;
    let hints = |hs: &[crate::overlay::Hint]| {
        hs.iter()
            .map(|h| {
                format!(
                    "{{\"key\":{},\"action\":{},\"primary\":{}}}",
                    json_str(&h.key),
                    json_str(&h.action),
                    h.primary
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    let card = match &overlay.card {
        Some(c) => format!(
            "{{\"title\":{},\"body\":{},\"detail\":{},\"hints\":[{}]}}",
            json_str(&c.title),
            json_str(&c.body),
            json_str(&c.detail),
            hints(&c.hints)
        ),
        None => "null".into(),
    };
    let badges = overlay
        .badges
        .iter()
        .map(|b| {
            format!(
                "{{\"tag\":{},\"body\":{},\"detail\":{},\"hints\":[{}]}}",
                json_str(&b.tag),
                json_str(&b.body),
                json_str(&b.detail),
                hints(&b.hints)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let state = match state {
        State::Connected => "connected",
        State::Reconnecting { .. } => "reconnecting",
        State::GaveUp { .. } => "gave_up",
    };
    let audio = match audio {
        Some(a) => {
            use std::sync::atomic::Ordering::Relaxed;
            format!(
                "{{\"packets\":{},\"lost\":{},\"dropped\":{},\"underruns\":{},\"played\":{}}}",
                a.packets.load(Relaxed),
                a.lost.load(Relaxed),
                a.dropped.load(Relaxed),
                a.underruns.load(Relaxed),
                a.played.load(Relaxed)
            )
        }
        None => "null".into(),
    };
    let login = match &overlay.login {
        Some(f) => {
            let status = match &f.status {
                crate::overlay::LoginStatus::Editing => "editing".to_string(),
                crate::overlay::LoginStatus::Submitting => "submitting".to_string(),
                crate::overlay::LoginStatus::Error(e) => format!("error: {e}"),
            };
            let focus = match f.focus {
                crate::overlay::Field::Account => "account",
                crate::overlay::Field::Password => "password",
            };
            // The account name is shown; the password only as its length, so
            // a snapshot or log never carries it.
            format!(
                "{{\"account\":{},\"password_len\":{},\"focus\":\"{focus}\",\"status\":{}}}",
                json_str(&f.account),
                f.password.chars().count(),
                json_str(&status)
            )
        }
        None => "null".into(),
    };
    format!(
        "{{\"state\":\"{state}\",\"grabbed\":{grabbed},\"login_window\":{at_login},\
         \"dim\":{},\"card\":{card},\"badges\":[{badges}],\"window\":[{w},{h}],\
         \"pointer\":\"{}\",\"picture\":[{pw},{ph}],\"audio\":{audio},\"login\":{login}}}",
        overlay.dim,
        if pointer_local { "local" } else { "video" }
    )
}

fn set_title(
    canvas: &mut WindowCanvas,
    base: &str,
    fps: f64,
    grabbed: bool,
    at_login: bool,
    state: &State,
) {
    let status = match state {
        State::Reconnecting { attempt, .. } => format!("reconnecting (attempt {attempt})"),
        State::GaveUp { .. } => "disconnected (Enter to retry)".into(),
        State::Connected if at_login => {
            "LOGIN WINDOW: type your Mac account and password to log in".into()
        }
        State::Connected if grabbed => format!("input → Mac ({} releases)", host_key().name),
        State::Connected => format!("input LOCAL ({} or click to grab)", host_key().name),
    };
    let _ = canvas
        .window_mut()
        .set_title(&format!("{base} — {fps:.0} fps — {status}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badges_avoid_the_picture_when_there_is_room() {
        // The Mac's picture in a wide window: bars left and right, wide
        // enough for the badges.
        let window = (1600.0, 678.0);
        let pic = picture_rect(window, (3456, 2234));
        assert!(pic.0 > 228.0);
        assert_eq!(badges_anchor(window, pic, 216.0, 18.0, 6.0), (6.0, 672.0));
        // The user's tiled window: bars of ~105 px, too narrow, so the badges
        // go into the picture's own bottom-left corner.
        let window = (1259.0, 678.0);
        let pic = picture_rect(window, (3456, 2234));
        let (x, bottom) = badges_anchor(window, pic, 216.0, 18.0, 6.0);
        assert!(x > pic.0);
        assert!(bottom <= pic.1 + pic.3 * (1.0 - DOCK_ZONE) + 0.01); // above the Dock
    }
}
