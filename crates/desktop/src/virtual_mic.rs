//! Linux virtual microphone audio sink.
//!
//! The preferred backend is native PipeWire: `pw-loopback` creates a virtual
//! `Audio/Source` (the microphone recording apps select) paired with a private
//! `Audio/Sink`, and `pw-cat --playback` streams our decoded PCM into that
//! sink. The fallback uses PulseAudio/PipeWire-Pulse
//! `module-pipe-source` loaded through `pactl`; decoded PCM is written to a
//! private FIFO owned by this process.
//!
//! Both backends are torn down cleanly on `finish`/`Drop`: child processes are
//! killed and reaped, and PulseAudio modules/FIFOs are unloaded and removed.

use crate::audio::AudioSink;

#[cfg(not(target_os = "linux"))]
pub fn open() -> Result<(Box<dyn AudioSink>, String), String> {
    Err(
        "virtual microphone is only available on Linux (PipeWire or PulseAudio); \
         use --audio-monitor device, file, or null instead"
            .into(),
    )
}

#[cfg(target_os = "linux")]
pub use linux::open;

#[cfg(target_os = "linux")]
mod linux {
    use super::AudioSink;
    use crate::audio::sample_to_i16;
    use std::ffi::{CString, c_char};
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Write};
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::raw::{c_int, c_ulong};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    const SAMPLE_RATE: u32 = shuttercast_codec::OPUS_SAMPLE_RATE;
    const CHANNELS: u16 = shuttercast_codec::OPUS_CHANNELS;
    /// One 20 ms mono s16le frame; fits in PIPE_BUF so a nonblocking write is
    /// atomic and cannot block the audio thread.
    const CHUNK_BYTES: usize = 960 * 2;
    const O_NONBLOCK: i32 = 0o4000;
    const F_GETFL: i32 = 3;
    const F_SETFL: i32 = 4;
    const PR_SET_PDEATHSIG: c_int = 1;
    const SIGTERM: c_int = 15;
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    unsafe extern "C" {
        fn mkfifo(pathname: *const c_char, mode: u32) -> c_int;
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        fn prctl(option: c_int, ...) -> c_int;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum BackendKind {
        PipeWire,
        Pulse,
    }

    impl BackendKind {
        fn label(self) -> &'static str {
            match self {
                Self::PipeWire => "PipeWire",
                Self::Pulse => "PulseAudio",
            }
        }
    }

    /// Chooses backends in preference order from tool and socket availability.
    pub(super) fn backend_order(
        pw_loopback: bool,
        pw_cat: bool,
        pipewire_socket: bool,
        pactl: bool,
    ) -> Vec<BackendKind> {
        let mut order = Vec::new();
        if pw_loopback && pw_cat && pipewire_socket {
            order.push(BackendKind::PipeWire);
        }
        if pactl {
            order.push(BackendKind::Pulse);
        }
        order
    }

    fn unavailable_message(
        pw_loopback: bool,
        pw_cat: bool,
        pipewire_socket: bool,
        pactl: bool,
    ) -> String {
        let mut missing = Vec::new();
        if !pw_loopback {
            missing.push("pw-loopback");
        }
        if !pw_cat {
            missing.push("pw-cat");
        }
        if pw_loopback && pw_cat && !pipewire_socket {
            missing.push("a running PipeWire session (XDG_RUNTIME_DIR/pipewire-0)");
        }
        if !pactl {
            missing.push("pactl");
        }
        format!(
            "virtual microphone needs PipeWire (pw-loopback + pw-cat) or PulseAudio (pactl); \
             missing: {}; install/start PipeWire-WirePlumber or PulseAudio (pulseaudio-utils), \
             or use --audio-monitor device, file, or null",
            missing.join(", ")
        )
    }

    fn tool_in_path(name: &str) -> bool {
        let Some(path) = std::env::var_os("PATH") else {
            return false;
        };
        std::env::split_paths(&path).any(|dir| {
            dir.join(name)
                .metadata()
                .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
        })
    }

    fn pipewire_socket_present() -> bool {
        let runtime_dir = std::env::var_os("PIPEWIRE_RUNTIME_DIR")
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()));
        runtime_dir.is_some_and(|dir| PathBuf::from(dir).join("pipewire-0").exists())
    }

    fn unique_suffix() -> String {
        let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        format!("{}-{nanos}-{sequence}", std::process::id())
    }

    pub(super) fn encode_pcm_s16le(samples: &[f32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for &sample in samples {
            bytes.extend_from_slice(&sample_to_i16(sample).to_le_bytes());
        }
        bytes
    }

    /// Opens the best available Linux virtual microphone backend.
    pub fn open() -> Result<(Box<dyn AudioSink>, String), String> {
        let pw_loopback = tool_in_path("pw-loopback");
        let pw_cat = tool_in_path("pw-cat");
        let pipewire_socket = pipewire_socket_present();
        let pactl = tool_in_path("pactl");
        let order = backend_order(pw_loopback, pw_cat, pipewire_socket, pactl);
        if order.is_empty() {
            return Err(unavailable_message(
                pw_loopback,
                pw_cat,
                pipewire_socket,
                pactl,
            ));
        }
        let mut failures = Vec::new();
        for kind in order {
            let result = match kind {
                BackendKind::PipeWire => open_pipewire(),
                BackendKind::Pulse => open_pulse(),
            };
            match result {
                Ok((sink, label)) => return Ok((Box::new(sink), label)),
                Err(err) => {
                    tracing::warn!(backend = kind.label(), %err, "virtual microphone backend failed");
                    failures.push(format!("{}: {err}", kind.label()));
                }
            }
        }
        Err(format!(
            "cannot start a virtual microphone ({}); check that PipeWire/WirePlumber or \
             PulseAudio is running, or use --audio-monitor device, file, or null",
            failures.join("; ")
        ))
    }

    struct PipeWireBackend {
        loopback: Child,
        player: Child,
        stdin: Option<ChildStdin>,
    }

    struct PulseBackend {
        module_id: String,
        fifo: Option<File>,
        fifo_path: PathBuf,
    }

    enum Backend {
        PipeWire(PipeWireBackend),
        Pulse(PulseBackend),
    }

    pub struct VirtualMicSink {
        backend: Option<Backend>,
        frames: u64,
        samples: u64,
    }

    impl VirtualMicSink {
        fn cleanup(&mut self) {
            let Some(backend) = self.backend.take() else {
                return;
            };
            match backend {
                Backend::PipeWire(mut pipewire) => {
                    pipewire.stdin.take();
                    kill_and_wait(&mut pipewire.player);
                    kill_and_wait(&mut pipewire.loopback);
                }
                Backend::Pulse(mut pulse) => {
                    pulse.fifo.take();
                    if let Err(err) = unload_pulse_module(&pulse.module_id) {
                        tracing::warn!(module_id = %pulse.module_id, %err, "cannot unload the virtual microphone PulseAudio module");
                    }
                    if let Err(err) = fs::remove_file(&pulse.fifo_path)
                        && err.kind() != io::ErrorKind::NotFound
                    {
                        tracing::warn!(path = %pulse.fifo_path.display(), %err, "cannot remove the virtual microphone FIFO");
                    }
                }
            }
        }
    }

    impl AudioSink for VirtualMicSink {
        fn write(&mut self, samples: &[f32]) -> Result<(), String> {
            if samples.is_empty() {
                return Ok(());
            }
            let bytes = encode_pcm_s16le(samples);
            let Some(backend) = self.backend.as_mut() else {
                return Err("virtual microphone sink is closed".into());
            };
            match backend {
                Backend::PipeWire(pipewire) => {
                    let stdin = pipewire
                        .stdin
                        .as_mut()
                        .ok_or_else(|| "virtual microphone sink is closed".to_string())?;
                    write_chunks(stdin, &bytes, "PipeWire")?;
                }
                Backend::Pulse(pulse) => {
                    let fifo = pulse
                        .fifo
                        .as_mut()
                        .ok_or_else(|| "virtual microphone sink is closed".to_string())?;
                    write_chunks(fifo, &bytes, "PulseAudio")?;
                }
            }
            self.frames += 1;
            self.samples += samples.len() as u64;
            Ok(())
        }

        fn finish(&mut self) {
            let was_open = self.backend.is_some();
            self.cleanup();
            if was_open {
                tracing::info!(
                    frames = self.frames,
                    samples = self.samples,
                    "virtual microphone sink finished"
                );
            }
        }
    }

    impl Drop for VirtualMicSink {
        fn drop(&mut self) {
            self.cleanup();
        }
    }

    fn write_chunks(writer: &mut impl Write, bytes: &[u8], backend: &str) -> Result<(), String> {
        for chunk in bytes.chunks(CHUNK_BYTES) {
            writer
                .write_all(chunk)
                .map_err(|err| describe_write_error(backend, &err))?;
        }
        Ok(())
    }

    fn describe_write_error(backend: &str, err: &io::Error) -> String {
        match err.kind() {
            io::ErrorKind::WouldBlock => {
                format!("{backend} virtual microphone pipe is full; audio frame dropped")
            }
            io::ErrorKind::BrokenPipe => format!(
                "{backend} virtual microphone closed unexpectedly; check that the audio server is running"
            ),
            _ => format!("{backend} virtual microphone write failed: {err}"),
        }
    }

    fn open_pipewire() -> Result<(VirtualMicSink, String), String> {
        let suffix = unique_suffix();
        let feed_sink = format!("shuttercast-mic-feed-{suffix}");
        let capture_props = format!(
            "media.class=Audio/Sink node.name={feed_sink} \
             node.description=\"Shuttercast microphone input\" audio.position=[MONO]"
        );
        let playback_props = "media.class=Audio/Source node.name=shuttercast-mic \
             node.description=\"Shuttercast Microphone\" audio.position=[MONO] node.virtual=true"
            .to_string();
        let mut loopback_command = Command::new("pw-loopback");
        loopback_command
            .arg("-n")
            .arg(format!("shuttercast-mic-loopback-{suffix}"))
            .arg("-c")
            .arg("1")
            .arg("-m")
            .arg("[ MONO ]")
            .arg("--latency")
            .arg("20ms")
            .arg("--capture-props")
            .arg(capture_props)
            .arg("--playback-props")
            .arg(playback_props)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        apply_pdeathsig(&mut loopback_command);
        let mut loopback = loopback_command
            .spawn()
            .map_err(|err| format!("cannot start pw-loopback: {err}"))?;
        if let Err(err) = wait_alive(&mut loopback, "pw-loopback", Duration::from_millis(120)) {
            kill_and_wait(&mut loopback);
            return Err(err);
        }

        let mut player_command = Command::new("pw-cat");
        player_command
            .arg("--playback")
            .arg("--raw")
            .arg("--format")
            .arg("s16")
            .arg("--rate")
            .arg(SAMPLE_RATE.to_string())
            .arg("--channels")
            .arg(CHANNELS.to_string())
            .arg("--latency")
            .arg("20ms")
            .arg("--target")
            .arg(&feed_sink)
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        apply_pdeathsig(&mut player_command);
        let mut player = match player_command.spawn() {
            Ok(player) => player,
            Err(err) => {
                kill_and_wait(&mut loopback);
                return Err(format!("cannot start pw-cat: {err}"));
            }
        };
        let stdin = match player.stdin.take() {
            Some(stdin) => stdin,
            None => {
                kill_and_wait(&mut player);
                kill_and_wait(&mut loopback);
                return Err("pw-cat did not provide a PCM input pipe".into());
            }
        };
        if let Err(err) = set_nonblocking(stdin.as_raw_fd()) {
            tracing::warn!(%err, "cannot make the pw-cat input pipe nonblocking");
            drop(stdin);
            kill_and_wait(&mut player);
            kill_and_wait(&mut loopback);
            return Err(format!("cannot configure the pw-cat input pipe: {err}"));
        }
        if let Err(err) = wait_alive(&mut player, "pw-cat", Duration::from_millis(60)) {
            drop(stdin);
            kill_and_wait(&mut player);
            kill_and_wait(&mut loopback);
            return Err(err);
        }
        let sink = VirtualMicSink {
            backend: Some(Backend::PipeWire(PipeWireBackend {
                loopback,
                player,
                stdin: Some(stdin),
            })),
            frames: 0,
            samples: 0,
        };
        Ok((
            sink,
            "virtual microphone \"Shuttercast Microphone\" (PipeWire)".into(),
        ))
    }

    fn open_pulse() -> Result<(VirtualMicSink, String), String> {
        let fifo_path =
            std::env::temp_dir().join(format!("shuttercast-mic-{}.fifo", unique_suffix()));
        create_fifo(&fifo_path)?;
        let load = Command::new("pactl")
            .arg("load-module")
            .arg("module-pipe-source")
            .arg("source_name=shuttercast-mic")
            .arg(format!("file={}", fifo_path.display()))
            .arg("format=s16le")
            .arg(format!("rate={SAMPLE_RATE}"))
            .arg(format!("channels={CHANNELS}"))
            .output();
        let output = match load {
            Ok(output) => output,
            Err(err) => {
                let _ = fs::remove_file(&fifo_path);
                return Err(format!("cannot start pactl: {err}"));
            }
        };
        if !output.status.success() {
            let _ = fs::remove_file(&fifo_path);
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!(
                "pactl load-module module-pipe-source failed ({}): {detail}",
                output.status
            ));
        }
        let module_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if module_id.is_empty() || module_id.parse::<u32>().is_err() {
            let _ = fs::remove_file(&fifo_path);
            if !module_id.is_empty() {
                let _ = unload_pulse_module(&module_id);
            }
            return Err(format!(
                "pactl returned an unexpected module id: {module_id:?}"
            ));
        }
        let fifo = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open(&fifo_path)
        {
            Ok(fifo) => fifo,
            Err(err) => {
                let _ = unload_pulse_module(&module_id);
                let _ = fs::remove_file(&fifo_path);
                return Err(format!(
                    "cannot open the virtual microphone FIFO {}: {err}",
                    fifo_path.display()
                ));
            }
        };
        let sink = VirtualMicSink {
            backend: Some(Backend::Pulse(PulseBackend {
                module_id,
                fifo: Some(fifo),
                fifo_path,
            })),
            frames: 0,
            samples: 0,
        };
        Ok((
            sink,
            "virtual microphone \"shuttercast-mic\" (PulseAudio)".into(),
        ))
    }

    fn create_fifo(path: &Path) -> Result<(), String> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| "virtual microphone FIFO path contains a NUL byte".to_string())?;
        // SAFETY: `c_path` is a valid NUL-terminated path for the call.
        let result = unsafe { mkfifo(c_path.as_ptr(), 0o600) };
        if result == 0 {
            Ok(())
        } else {
            let err = io::Error::last_os_error();
            Err(format!(
                "cannot create the virtual microphone FIFO {}: {err}",
                path.display()
            ))
        }
    }

    fn set_nonblocking(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fd` is an open file descriptor and fcntl is called with
        // the flags variant appropriate for F_GETFL/F_SETFL.
        let flags = unsafe { fcntl(fd, F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let result = unsafe { fcntl(fd, F_SETFL, flags | O_NONBLOCK) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn apply_pdeathsig(command: &mut Command) {
        // SAFETY: pre_exec runs after fork before exec; prctl is
        // async-signal-safe and only arranges cleanup if this process dies.
        unsafe {
            command.pre_exec(|| {
                if prctl(PR_SET_PDEATHSIG, SIGTERM as c_ulong) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    fn wait_alive(child: &mut Child, name: &str, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Err(format!(
                        "{name} exited during startup ({status}); check that PipeWire/WirePlumber is running"
                    ));
                }
                Ok(None) => {}
                Err(err) => return Err(format!("cannot poll {name}: {err}")),
            }
            if Instant::now() >= deadline {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill_and_wait(child: &mut Child) {
        let _ = child.kill();
        let _ = child.wait();
    }

    fn unload_pulse_module(module_id: &str) -> Result<(), String> {
        let output = Command::new("pactl")
            .arg("unload-module")
            .arg(module_id)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|err| format!("cannot run pactl unload-module: {err}"))?;
        if output.status.success() {
            return Ok(());
        }
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(format!(
            "pactl unload-module {module_id} failed ({}): {detail}",
            output.status
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn pcm_s16le_encoding_is_mono_little_endian_and_clamped() {
            let bytes = encode_pcm_s16le(&[0.0, 0.5, -0.5, 1.5, f32::NAN, -2.0]);
            assert_eq!(bytes.len(), 12);
            assert_eq!(i16::from_le_bytes([bytes[0], bytes[1]]), 0);
            assert_eq!(i16::from_le_bytes([bytes[2], bytes[3]]), sample_to_i16(0.5));
            assert_eq!(
                i16::from_le_bytes([bytes[4], bytes[5]]),
                sample_to_i16(-0.5)
            );
            assert_eq!(i16::from_le_bytes([bytes[6], bytes[7]]), i16::MAX);
            assert_eq!(i16::from_le_bytes([bytes[8], bytes[9]]), 0);
            assert_eq!(i16::from_le_bytes([bytes[10], bytes[11]]), i16::MIN + 1);
        }

        #[test]
        fn backend_order_prefers_pipewire_then_falls_back_to_pulse() {
            assert_eq!(
                backend_order(true, true, true, true),
                vec![BackendKind::PipeWire, BackendKind::Pulse]
            );
            assert_eq!(
                backend_order(true, true, true, false),
                vec![BackendKind::PipeWire]
            );
            assert_eq!(
                backend_order(true, true, false, true),
                vec![BackendKind::Pulse]
            );
            assert_eq!(
                backend_order(false, true, true, true),
                vec![BackendKind::Pulse]
            );
            assert_eq!(
                backend_order(false, false, true, true),
                vec![BackendKind::Pulse]
            );
            assert!(backend_order(false, false, false, false).is_empty());
        }

        #[test]
        fn unavailable_message_is_actionable() {
            let message = unavailable_message(false, false, false, false);
            assert!(message.contains("PipeWire"));
            assert!(message.contains("pw-loopback"));
            assert!(message.contains("pactl"));
            assert!(message.contains("--audio-monitor"));
            assert!(message.contains("device"));
            let message = unavailable_message(true, true, false, false);
            assert!(message.contains("PipeWire session"));
            assert!(!message.contains("missing: pw-loopback"));
            assert!(message.contains("missing: a running PipeWire session"));
            assert!(message.contains("pactl"));
        }
    }
}
