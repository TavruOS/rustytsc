//! `rustytsc-session`: one RDP connection in a Wayland window.
//!
//! Reads an `.rdp` file and/or mstsc-style switches, connects with FreeRDP on its own
//! thread, and shows the desktop in an xdg_toplevel. Exit status: 0 for a normal end
//! (local close or server logoff), 1 for a connection error, 2 for bad usage or setup.

pub(crate) mod app;
mod bridge;
mod cli;
mod clipformat;
mod cliptext;
mod cursor;
mod desktop;
mod keymap;
mod outputs;
mod pipe;
mod prompt;
#[cfg(test)]
mod prompt_ipc;
mod render;
mod sound;
mod ui;

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use freerdp::sys::{
    FreeRDP_Settings_Keys_Bool as B, FreeRDP_Settings_Keys_String as S, FreeRDP_Settings_Keys_UInt32 as U,
};
use freerdp::{DisconnectReason, FileTrust, Session, Settings};
use rdpfile::{RdpConfig, RdpFile, ScreenMode};
use smithay_client_toolkit::reexports::calloop::{channel, EventLoop};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use wayland_client::{globals::registry_queue_init, Connection};

use crate::app::App;
use crate::bridge::{Bridge, Shared};

/// Make C's stdout line-buffered. FreeRDP writes its INFO and DEBUG lines there; into a
/// pipe or file (the live test runner's log, `| tee`) the C library would otherwise hold
/// them in a 4 KB block until it fills or the process exits, so a log read while the
/// session runs misses them.
fn line_buffered_stdout() {
    extern "C" {
        static mut stdout: *mut libc::FILE;
    }
    // Safety: called before any other thread exists or anything was written to stdout;
    // setvbuf must come before the first output on the stream.
    unsafe {
        let out = stdout;
        if !out.is_null() {
            libc::setvbuf(out, std::ptr::null_mut(), libc::_IOLBF, 0);
        }
    }
}

/// Parse the command line, then [`run`] the session; prints usage on bad arguments.
fn main() -> ExitCode {
    // First thing, while this is the only thread.
    render::quiet_driver_probing();
    line_buffered_stdout();
    let opts =match cli::parse(std::env::args().skip(1)) {
        Ok(o) if o.help => {
            println!("{}", cli::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(o) => o,
        Err(e) => {
            eprintln!("rustytsc-session: {e}\n{}", cli::USAGE);
            return ExitCode::from(2);
        }
    };
    match run(opts) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("rustytsc-session: {e}");
            ExitCode::from(2)
        }
    }
}

/// Connect to Wayland, build the settings, start the session and run the event loop
/// until the session ends. Errors are setup failures; connection failures are reported
/// and turned into the exit status.
fn run(opts: cli::Options) -> Result<ExitCode, String> {
    freerdp::check_library()?;
    let file = match &opts.file {
        Some(p) => Some(RdpFile::read(p).map_err(|e| format!("{}: {e}", p.display()))?),
        None => None,
    };
    let cfg = file.as_ref().map(RdpFile::config).unwrap_or_default();
    // Like mstsc, a signed file whose signature doesn't hold (changed after signing, or
    // a setting slipped in outside the signature) isn't used, unless you vouch for it.
    if let Some(rdpfile::sign::Signature::Invalid(why)) = file.as_ref().map(rdpfile::sign::check) {
        let why = prompt::clean(&why, false);
        if !opts.trust_file {
            return Err(format!("the file's signature is invalid: {why}. Not connecting (--trust-file connects anyway, for a file you made yourself)"));
        }
        eprintln!("warning: the file's signature is invalid: {why}; connecting anyway (--trust-file)");
    }

    let conn = Connection::connect_to_env().map_err(|e| format!("no Wayland display: {e}"))?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn).map_err(|e| format!("Wayland registry: {e}"))?;
    let qh = queue.handle();
    let mut event_loop: EventLoop<App> = EventLoop::try_new().map_err(|e| format!("event loop: {e}"))?;
    let shared = Arc::new(Shared { desktop: Mutex::new(Default::default()), paint_queued: AtomicBool::new(false), frames: Default::default(), gfx_queued: Default::default(), gfx_bytes: Default::default(), closing: AtomicBool::new(false), audio: Default::default() });
    let mut app = App::new(&conn, &globals, &qh, event_loop.handle(), shared.clone())?;
    // Two roundtrips: one for the globals' initial events, one for the outputs' details.
    for _ in 0..2 {
        queue.roundtrip(&mut app).map_err(|e| format!("Wayland: {e}"))?;
    }
    if opts.list {
        print!("{}", outputs::listing(&app.outputs()));
        return Ok(ExitCode::SUCCESS);
    }
    if opts.capabilities {
        for (name, ok, why) in app.capabilities() {
            println!("capability {name}: {} ({why})", if ok { "yes" } else { "no" });
        }
        return Ok(ExitCode::SUCCESS);
    }

    let fullscreen = opts.fullscreen || (opts.width.is_none() && cfg.display.screen_mode == ScreenMode::Fullscreen);
    let (width, height) = desktop_size(&opts, &cfg, fullscreen, app.output_pixels());
    let mut settings = build_settings(&opts, file.as_ref(), width, height).map_err(|e| format!("settings: {e}"))?;
    let host = settings.server_hostname().unwrap_or_default();
    if host.is_empty() {
        return Err("no remote computer given (full address or /v:)".into());
    }
    let multi = cfg.display.use_multimon || opts.multimon;
    let span = cfg.display.span || opts.span;
    let mut size = (width, height);
    if multi || span {
        match plan(&app, fullscreen, span, &cfg.display.selected_monitors) {
            Ok(p) => {
                settings.set_layout(&p.layout).map_err(|e| format!("monitor layout: {e}"))?;
                size = (p.layout.desktop_width as u32, p.layout.desktop_height as u32);
                eprintln!("{} across {} monitors", if span { "spanning" } else { "multi-monitor" }, p.layout.outputs.len());
                app.plan = Some(p);
                // Follow monitor changes, as dynamic resolution follows the window.
                if cfg.display.dynamic_resolution {
                    app.hotplug = Some(app::multi::Hotplug { span, selected: cfg.display.selected_monitors.clone() });
                }
            }
            Err(why) => eprintln!("note: {why}; using one window"),
        }
    }
    let shown = prompt::clean(&host, false);
    eprintln!("connecting to {shown} ({}x{}{})", size.0, size.1, if fullscreen { ", fullscreen" } else { "" });
    // The cleaned name: the host comes from a possibly untrusted file, and the title is
    // shown by the compositor and our own title bar.
    app.title = format!("{shown} - Remote Desktop Connection");
    app.host = shown.clone();
    app.bar_enabled = cfg.display.connection_bar;
    // The layout fixes each monitor's size; resizing to one window would undo it.
    // A window the compositor doesn't size stays within 85% of the (primary) screen,
    // so leaving fullscreen leaves its title bar reachable.
    let outs = app.outputs();
    let screen = app.plan.as_ref().map_or_else(|| outputs::primary(&outs), |p| p.primary);
    app.screen_max = outs.iter().find(|o| o.info.id == screen).map(|o| {
        let k = 0.85;
        ((o.info.logical_width as f64 * k) as u32, (o.info.logical_height as f64 * k) as u32)
    });
    app.dynamic_resolution = cfg.display.dynamic_resolution && !cfg.display.smart_sizing && app.plan.is_none();
    app.bar_pinned = cfg.display.pin_connection_bar;
    app.set_keyboard_hook(cfg.keyboard_hook);
    app.start_fullscreen = fullscreen;

    let (tx, rx) = channel::channel();
    app.tx = Some(tx.clone());
    app.start_test_panel(&tx);
    let gpu_pipeline = app.gpu.is_some();
    // Our own player unless RUSTYTSC_AUDIO=freerdp (FreeRDP's PulseAudio backend, to compare).
    let audio = (std::env::var("RUSTYTSC_AUDIO").as_deref() != Ok("freerdp"))
        .then(|| (opts.audio_latency.unwrap_or(audio::DEFAULT_TARGET_MS), shared.audio.clone()));
    let bridge = Bridge { shared: shared.clone(), tx, allow_store: !opts.public, auth_count: 0, cursors: Default::default(), gpu_pipeline, audio };
    app.session = Some(Session::start(settings, bridge).map_err(|e| format!("session: {e}"))?);

    WaylandSource::new(conn, queue).insert(event_loop.handle()).map_err(|e| format!("event loop: {e}"))?;
    event_loop
        .handle()
        .insert_source(rx, |ev, _, app: &mut App| {
            if let channel::Event::Msg(m) = ev {
                let qh = app.qh();
                app.on_event(m, &qh);
            }
        })
        .map_err(|e| format!("event loop: {e}"))?;

    while app.ended.is_none() {
        if let Err(e) = event_loop.dispatch(None, &mut app) {
            eprintln!("Wayland connection lost: {e}");
            break;
        }
    }
    // No more frames run from here on: the channel thread must not wait for room in the
    // queue (the session can't finish tearing down while it does).
    shared.closing.store(true, Ordering::Release);
    if let Some(s) = app.session.take() {
        s.disconnect();
        s.join();
    }
    Ok(match app.ended.take().unwrap_or(DisconnectReason::Local) {
        DisconnectReason::Local => ExitCode::SUCCESS,
        DisconnectReason::Server { error_info } => {
            if error_info != 0 {
                eprintln!("The remote session ended (error info {error_info:#x}).");
            }
            ExitCode::SUCCESS
        }
        DisconnectReason::Error(e) => {
            eprintln!("Connection failed: {e}");
            ExitCode::from(1)
        }
    })
}

/// The monitor layout for `use multimon` / `span monitors`: the local outputs (only the
/// `selected` IDs, if any, as `/l` lists them), one RDP monitor each or one spanning
/// them. Needs fullscreen and the GPU renderer (the extra windows draw only through it).
/// The error says why the session uses one window instead.
fn plan(app: &App, fullscreen: bool, span: bool, selected: &[u32]) -> Result<app::multi::Plan, String> {
    if !fullscreen {
        return Err("multi-monitor needs fullscreen".into());
    }
    if std::env::var("RUSTYTSC_RENDERER").is_ok_and(|v| v == "shm") {
        return Err("multi-monitor needs the GPU renderer".into());
    }
    app::multi::build_plan(app.outputs(), span, selected)
}

/// Desktop size in pixels: the output's size when fullscreen, else `/w`/`/h`, the file's
/// `desktopwidth`/`desktopheight`, or 80% of the output (1280×800 if it's unknown).
/// Widths are rounded down to even, as some servers require.
fn desktop_size(opts: &cli::Options, cfg: &RdpConfig, fullscreen: bool, output: Option<(u32, u32)>) -> (u32, u32) {
    let (w, h) = if fullscreen {
        output.unwrap_or((1920, 1080))
    } else {
        opts.width
            .zip(opts.height)
            .or(cfg.display.width.zip(cfg.display.height))
            .or(output.map(|(w, h)| (w * 4 / 5, h * 4 / 5)))
            .unwrap_or((1280, 800))
    };
    (w.clamp(200, 8192) & !1, h.clamp(200, 8192))
}

/// FreeRDP settings from the file (redirections only if trusted) and the switches, which
/// win over the file. One window for now: multi-monitor settings are turned off.
fn build_settings(opts: &cli::Options, file: Option<&RdpFile>, width: u32, height: u32) -> Result<Settings, freerdp::Error> {
    let mut s = Settings::new()?;
    s.apply_client_defaults()?;
    if let Some(f) = file {
        let trust = if opts.trust_file {
            FileTrust::Trusted
        } else {
            let a = rdpfile::trust::assess(f);
            eprintln!("{}", prompt::clean(&a.to_string(), true));
            if opts.allow.is_empty() {
                eprintln!("redirections from this file are off (allow some with /allow:clipboard,...)");
            } else {
                eprintln!("allowed from this file: {:?}", opts.allow);
            }
            FileTrust::Untrusted { allow: &opts.allow }
        };
        s.apply_rdp_file(f, trust)?;
    }
    if let Some(v) = &opts.server {
        let a = rdpfile::Address::parse(v, 3389).ok_or(freerdp::Error::Setting("/v: address"))?;
        s.set_server(&a.host, a.port)?;
    }
    if let Some(g) = &opts.gateway {
        s.set_string(S::FreeRDP_GatewayHostname, Some(g))?;
        s.set_bool(B::FreeRDP_GatewayEnabled, true)?;
    }
    if opts.admin {
        s.set_bool(B::FreeRDP_ConsoleSession, true)?;
    }
    if opts.restricted_admin {
        s.set_bool(B::FreeRDP_RestrictedAdminModeRequired, true)?;
    }
    if opts.remote_guard {
        s.set_bool(B::FreeRDP_RemoteCredentialGuard, true)?;
    }
    if opts.prompt {
        s.set_string(S::FreeRDP_Password, None)?;
    }
    for k in [B::FreeRDP_UseMultimon, B::FreeRDP_ForceMultimon, B::FreeRDP_SpanMonitors, B::FreeRDP_SmartSizing] {
        s.set_bool(k, false)?;
    }
    s.set_u32(U::FreeRDP_DesktopWidth, width)?;
    s.set_u32(U::FreeRDP_DesktopHeight, height)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_rules() {
        let cfg = RdpConfig::default();
        let o = cli::parse(["/v:h".to_string()]).unwrap();
        assert_eq!(desktop_size(&o, &cfg, true, Some((2560, 1440))), (2560, 1440));
        assert_eq!(desktop_size(&o, &cfg, false, Some((2560, 1440))), (2048, 1152));
        assert_eq!(desktop_size(&o, &cfg, false, None), (1280, 800));
        let o = cli::parse(["/v:h", "/w:1023", "/h:700"].map(String::from)).unwrap();
        assert_eq!(desktop_size(&o, &cfg, false, None), (1022, 700));
    }
}
