//! A bridge session for a wired (USB) DualSense. See `crate::wired`.
//!
//! Same shape as the Bluetooth session, without the Bluetooth parts: the
//! controller's reports are already in USB form, output reports go to it
//! directly, and the game's 4-channel audio (speaker + haptics) is played
//! into the controller's own sound device.
use super::{expired, probe_input, BridgeState, InitialGuide, Session, SessionProgress};
use crate::{
    config::Config,
    hid::HidDevice,
    hidhide,
    report::{self, InputReport},
    viiper,
    wired::{AudioQueue, Renderer},
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, Instant},
};

/// What the virtual controller's callbacks hand to the output thread.
struct Shared {
    audio: Mutex<AudioQueue>,
    /// The game's latest output report (rumble, triggers, lights).
    output: Mutex<[u8; 47]>,
    game_revision: AtomicU64,
    light_revision: AtomicU64,
    failed: AtomicBool,
}

static TARGET: RwLock<Option<(usize, Arc<Shared>)>> = RwLock::new(None);

fn with_target(handle: usize, f: impl FnOnce(&Shared)) {
    if let Ok(g) = TARGET.try_read() {
        if let Some((h, shared)) = g.as_ref() {
            if *h == handle {
                f(shared);
            }
        }
    }
}

extern "C" fn on_output(handle: usize, p: *const viiper::DsOutputState) {
    if !p.is_null() {
        let payload = unsafe { std::ptr::read_unaligned(p) }.to_payload();
        with_target(handle, |s| {
            if let Ok(mut o) = s.output.lock() {
                *o = payload;
            }
            s.game_revision.fetch_add(1, Ordering::Release);
        });
    }
}

extern "C" fn on_audio(handle: usize, p: *const u8, len: usize) {
    if !p.is_null() && len > 0 && len <= 65536 {
        let data = unsafe { std::slice::from_raw_parts(p, len) };
        with_target(handle, |s| {
            if let Ok(mut q) = s.audio.lock() {
                q.push(data);
            }
        });
    }
}

extern "C" fn on_reset(handle: usize) {
    with_target(handle, |s| {
        if let Ok(mut q) = s.audio.lock() {
            q.clear();
        }
    });
}

/// Forgets the callback target when the session ends.
struct TargetGuard;
impl Drop for TargetGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = TARGET.write() {
            *g = None;
        }
    }
}

/// Sends output reports and plays the audio, until `running` goes false.
fn output_thread(
    physical: Arc<HidDevice>,
    shared: Arc<Shared>,
    running: Arc<AtomicBool>,
    state: Arc<BridgeState>,
) {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        );
    }
    let mut renderer = match crate::wired::container_id(&physical.path)
        .ok_or_else(|| "the controller's device container was not found".to_string())
        .and_then(|c| unsafe { Renderer::open(c) })
    {
        Ok(r) => Some(r),
        Err(e) => {
            state.log(format!("Wired: haptics and speaker unavailable ({e})"));
            None
        }
    };
    let (mut game_sent, mut light_sent) = (0u64, 0u64);
    let mut failures = 0;
    while running.load(Ordering::Acquire) {
        match renderer.as_mut() {
            Some(r) => {
                if let Err(e) = unsafe { r.feed(&shared.audio, 5) } {
                    state.log(format!("Wired: haptics and speaker stopped ({e})"));
                    renderer = None;
                }
            }
            None => std::thread::sleep(Duration::from_millis(2)),
        }
        let game = shared.game_revision.load(Ordering::Acquire);
        let light = shared.light_revision.load(Ordering::Acquire);
        if game == game_sent && light == light_sent {
            continue;
        }
        // A change from the game resends its report; a light change alone
        // sends only the light, so trigger effects aren't restarted.
        let mut payload = if game != game_sent {
            shared.output.lock().map(|o| *o).unwrap_or([0; 47])
        } else {
            [0; 47]
        };
        (game_sent, light_sent) = (game, light);
        crate::mic_mute::apply(&mut payload);
        let mut usb = [0u8; 48];
        usb[0] = 0x02;
        usb[1..].copy_from_slice(&payload);
        if physical.write_result(&usb, 100).is_ok() {
            failures = 0;
        } else {
            failures += 1;
            if failures >= 10 {
                shared.failed.store(true, Ordering::Release);
            }
        }
    }
}

pub(super) fn run_session(
    cfg: &Config,
    physical: Arc<HidDevice>,
    state: &Arc<BridgeState>,
    started: Instant,
    limit: Option<Duration>,
    progress: &mut SessionProgress,
) -> Result<(), String> {
    if probe_input(
        || physical.read_result(20),
        || expired(started, limit, state),
    )?
    .is_none()
    {
        return Ok(());
    }
    // Over USB the identity reports are already what a USB host expects.
    let mut features = Vec::new();
    for (id, length) in [(0x05u8, 41usize), (0x09, 20), (0x20, 64)] {
        let mut report = None;
        for _ in 0..3 {
            if expired(started, limit, state) {
                return Ok(());
            }
            match physical.feature_report(id, length, 500) {
                Ok(value) if value.len() == length && value[0] == id => {
                    report = Some(value);
                    break;
                }
                Ok(_) => {}
                Err(e) => progress.resource_busy |= e.raw_os_error() == Some(170),
            }
        }
        features.push(report.ok_or_else(|| {
            crate::tr!(
                bridge_could_not_obtain_physical_feature_0x_no,
                report = format!("{:02X}", id)
            )
        })?);
    }
    let mac = features[1][1..7]
        .iter()
        .rev()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    crate::share::configure(cfg.share_settings());
    crate::replay::configure(cfg.replay_settings());
    struct ReplayActive;
    impl Drop for ReplayActive {
        fn drop(&mut self) {
            crate::replay::set_active(false);
        }
    }
    crate::replay::set_active(true);
    let _replay_active = ReplayActive;
    let mut share_filter = crate::share::ShareFilter::default();
    let mut guide = InitialGuide {
        ready: false,
        released_at: None,
    };
    state.log(format!(
        "Wired: DualSense ({:04X}) over USB. Creating a virtual USB device…",
        physical.product_id
    ));
    let usbip_exe = crate::dependency_paths::Component::Usbip
        .resolve(&cfg.usbip_directory)
        .ok_or(crate::tr!(attach_cannot_find_usb_ip_win2_usbip_exe))?;
    let server = viiper::Viiper::start(&format!("127.0.0.1:{}", cfg.port))
        .ok_or(crate::tr!(bridge_could_not_start_the_usb_server_check))?;
    crate::attach::cleanup_owned(&usbip_exe, cfg.port, server.bus_id(), || {
        expired(started, limit, state)
    })?;
    let pid = if physical.product_id == viiper::PID_DUALSENSE_EDGE && !cfg.edge_as_ds {
        viiper::PID_DUALSENSE_EDGE
    } else {
        viiper::PID_DUALSENSE
    };
    let serial = physical.serial_number();
    let device = server
        .create_dualsense_with_identity(viiper::VID_SONY, pid, false, serial.as_deref(), Some(&mac))
        .ok_or(crate::tr!(bridge_could_not_create_virtual_dualsense))?;
    if pid == viiper::PID_DUALSENSE && !device.use_physical_usb_profile() {
        return Err(crate::tr!(bridge_viiper_does_not_support_the_usb_audio).into());
    }
    state.monitor.edge.store(
        physical.product_id == viiper::PID_DUALSENSE_EDGE,
        Ordering::Relaxed,
    );
    let mut session = Session {
        device,
        _server: server,
        hider: None,
        output_running: Arc::new(AtomicBool::new(true)),
        output: None,
        state: state.clone(),
        ude_port: None,
        usbip_exe,
    };
    for report in &features {
        if !session.device.set_feature_report(report) {
            return Err(crate::tr!(
                bridge_viiper_could_not_set_physical_feature_0x,
                report = format!("{:02X}", report[0])
            ));
        }
    }
    session
        .device
        .send_raw_report(&report::neutral_usb_report());
    if cfg.hide_device {
        let id = hidhide::interface_path_to_instance_id(&physical.path).ok_or(crate::tr!(
            bridge_could_not_identify_the_physical_device_instance
        ))?;
        session.hider = Some(hidhide::Hider::engage(&[id])?);
        state.hidhide_healthy.store(true, Ordering::Release);
    }
    if expired(started, limit, state) {
        return Ok(());
    }
    let shared = Arc::new(Shared {
        audio: Mutex::new(AudioQueue::new(cfg.wired_audio_buffer_ms as u32)),
        output: Mutex::new([0; 47]),
        game_revision: AtomicU64::new(0),
        light_revision: AtomicU64::new(0),
        failed: AtomicBool::new(false),
    });
    {
        let mut g = TARGET
            .write()
            .map_err(|_| crate::tr!(bridge_callback_registration_incomplete))?;
        *g = Some((session.device.handle(), shared.clone()));
    }
    let _target = TargetGuard;
    if !session.device.set_output_callback(on_output) {
        return Err(crate::tr!(bridge_libviiper_does_not_support_output_callbacks_use).into());
    }
    if (cfg.audio_enabled || cfg.haptics_enabled)
        && (!session.device.set_audio_callback(on_audio)
            || !session.device.set_reset_callback(on_reset))
    {
        return Err(crate::tr!(bridge_libviiper_does_not_support_audio_haptics_or).into());
    }
    {
        let (physical, shared, running, state) = (
            physical.clone(),
            shared.clone(),
            session.output_running.clone(),
            state.clone(),
        );
        session.output = Some(
            std::thread::Builder::new()
                .name("wired-output".into())
                .spawn(move || output_thread(physical, shared, running, state))
                .map_err(|e| {
                    crate::tr!(
                        bridge_could_not_start_output_thread,
                        error = crate::i18n_arg!(e)
                    )
                })?,
        );
    }
    session.ude_port = Some(session._server.attach_prepared(
        &session.usbip_exe,
        cfg.port,
        || expired(started, limit, state),
    )?);
    let attached_at = Instant::now();
    progress.connected_for = Some(Duration::ZERO);
    let mut stable = false;
    state.connected.store(true, Ordering::Release);
    state.monitor.reset();
    state.monitor.connection(true);
    state.monitor.battery.connect();
    state.log_message(
        crate::i18n::MessageId::bridge_bridge_connected_input_output_and_audio_are,
        crate::tr!(bridge_bridge_connected_input_output_and_audio_are),
    );
    crate::sounds::controller(crate::sounds::Sound::BridgeStarted);
    let mut mute = crate::mic_mute::Mute::start();
    let mut activity = crate::capture::Activity::default();
    let mut last_valid = Instant::now();
    let mut last_hidhide_check = Instant::now();
    while !expired(started, limit, state) {
        if shared.failed.load(Ordering::Acquire) {
            return Err(
                crate::tr!(bridge_repeated_writes_to_the_physical_controller_failed).into(),
            );
        }
        if last_valid.elapsed() >= Duration::from_secs(3) {
            return Err(crate::tr!(bridge_no_valid_controller_input_for_3_seconds).into());
        }
        let data = match physical.read_result(20) {
            Ok(Some(data)) => data,
            Ok(None) => continue,
            Err(e) => return Err(format!("Could not read the wired controller: {e}")),
        };
        state.frames_in.fetch_add(1, Ordering::Relaxed);
        let Some(report) = InputReport::new(data) else {
            state.invalid_frames.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if let Some(s) = report.parse() {
            if let Some(raw) = report.battery_byte() {
                state.monitor.battery.observe(raw);
            }
            state.monitor.input(s);
        }
        let Some(mut usb) = report.usb_payload() else {
            state.invalid_frames.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        crate::deadzone::apply(&mut usb);
        if activity.used(
            &usb,
            Instant::now(),
            crate::share::HUB.bar_open.load(Ordering::Acquire),
        ) {
            crate::capture::controller_used();
        }
        guide.apply(&mut usb, attached_at.elapsed());
        // The controller's microphone isn't passed through over USB yet, so
        // the Mute button only keeps its light on.
        mute.filter(&mut usb, false);
        let battery = state
            .monitor
            .battery
            .snapshot()
            .view(state.monitor.battery.now());
        if mute
            .update(
                battery.percent,
                battery.status == crate::battery::Status::Discharging,
            )
            .is_some()
        {
            shared.light_revision.fetch_add(1, Ordering::Release);
        }
        crate::share::filter(&mut share_filter, &mut usb, attached_at.elapsed());
        if !session.device.send_raw_report(&usb) {
            return Err(crate::tr!(bridge_could_not_submit_virtual_device_input).into());
        }
        state.frames_out.fetch_add(1, Ordering::Relaxed);
        last_valid = Instant::now();
        progress.connected_for = Some(attached_at.elapsed());
        if !stable {
            stable = state.confirm_stable_connection(attached_at.elapsed());
        }
        if last_hidhide_check.elapsed() >= Duration::from_secs(5) {
            state.hidhide_healthy.store(
                session.hider.as_ref().is_some_and(|h| h.is_active()),
                Ordering::Release,
            );
            last_hidhide_check = Instant::now();
        }
    }
    Ok(())
}
