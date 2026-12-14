//! Sound capture (Windows only): programs, output devices and microphones.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use wasapi::{
    AudioClient, DeviceEnumerator, Direction, SampleType, SessionState, StreamMode, WaveFormat,
};
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED};
use windows::Win32::System::Diagnostics::ToolHelp::*;

use crate::audio::{CHANNELS, Encoder, FRAME, RATE};
use crate::lang::{t, tr};
use crate::mixer::Mixer;
use crate::protocol::now;
use crate::sound::{Named, SoundSource};
use crate::spawn;
use crate::volume::{Gain, Volume};

/// Windows delivers the sound of a program late. Measured against capturing
/// the whole system: 32 ms. We account for it so that the picture matches the sound exactly.
const PROGRAM_DELAY: i64 = 320_000;
/// Sound arrives in chunks of 10 ms, and now and then Windows delivers two at once.
const CHUNK_DELAY: i64 = 250_000;
/// How often to check that the program is still running.
const CHECK: Duration = Duration::from_secs(2);

/// What exactly to capture.
#[derive(Clone)]
enum Target {
    /// This program and the ones it started.
    Program { id: u32, exe: String },
    /// Everything except this program and the ones it started. This way a viewer opened
    /// on the same PC does not get into the stream, and there is no echo.
    AllExcept(u32),
    /// Everything that plays on this device.
    Output(String),
    /// An empty id is the default microphone.
    Mic(String),
}

/// A source that was found on this computer.
pub struct Input {
    target: Target,
    pub label: String,
    gain: Gain,
}

impl Input {
    /// A viewer opened on this computer would get back into the stream:
    /// straight from the system or from the speakers through the microphone.
    pub fn would_echo(&self) -> bool {
        !matches!(self.target, Target::Program { .. })
    }
}

/// Running programs: the number, the number of the one that started it, and the file name.
struct Processes(HashMap<u32, (u32, String)>);

impl Processes {
    fn list() -> Result<Self> {
        let mut found = HashMap::new();
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
            let mut entry = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut next = Process32FirstW(snapshot, &mut entry);
            while next.is_ok() {
                let end = entry.szExeFile.iter().position(|char| *char == 0);
                let exe = &entry.szExeFile[..end.unwrap_or(entry.szExeFile.len())];
                let exe = String::from_utf16_lossy(exe);
                found.insert(entry.th32ProcessID, (entry.th32ParentProcessID, exe));
                next = Process32NextW(snapshot, &mut entry);
            }
            let _ = CloseHandle(snapshot);
        }
        Ok(Self(found))
    }

    fn exe(&self, id: u32) -> Option<&str> {
        self.0.get(&id).map(|(_, exe)| exe.as_str())
    }

    /// Those who started this program, from the nearest one. Numbers of finished programs
    /// are reused, so in theory there may be a loop, hence the limit.
    fn ancestors(&self, id: u32) -> impl Iterator<Item = u32> {
        let parent = |id: &u32| self.0.get(id).map(|(parent, _)| *parent);
        std::iter::successors(parent(&id), move |id| parent(id)).take(32)
    }

    /// Browsers and messengers play sound from a helper process with the same file name.
    /// We need the main one: it includes the helpers even if they are restarted.
    fn main_process(&self, id: u32) -> u32 {
        let exe = self.exe(id);
        self.ancestors(id)
            .take_while(|id| exe.is_some() && self.exe(*id) == exe)
            .last()
            .unwrap_or(id)
    }

    /// Main processes with this file name.
    fn find(&self, exe: &str) -> Vec<u32> {
        let same = self.0.iter().filter(|(_, (_, other))| other == exe);
        let mut found: Vec<_> = same.map(|(id, _)| self.main_process(*id)).collect();
        found.sort();
        found.dedup();
        found
    }
}

/// File name without the extension.
fn program_label(exe: &str) -> String {
    exe.strip_suffix(".exe").unwrap_or(exe).to_owned()
}

/// Programs that have opened the sound, the same ones as in the Windows volume mixer.
fn programs(processes: &Processes) -> Result<Vec<u32>> {
    let ours = processes.exe(std::process::id());
    let mut found = Vec::new();
    for device in &DeviceEnumerator::new()?.get_device_collection(Direction::Render)? {
        let sessions = device?.get_iaudiosessionmanager()?.get_audiosessionenumerator()?;
        for session in &sessions {
            let session = session?;
            let Ok(id) = session.get_process_id() else { continue };
            let exe = processes.exe(id);
            // Number 0 is the system sounds.
            if id != 0
                && exe.is_some()
                && exe != ours
                && session.get_state()? != SessionState::Expired
            {
                found.push(processes.main_process(id));
            }
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

/// Connected devices: id and name. The default one comes first.
fn devices(direction: Direction) -> Result<Vec<(String, String)>> {
    let enumerator = DeviceEnumerator::new()?;
    let default = enumerator.get_default_device(direction).and_then(|device| device.get_id());
    let default = default.unwrap_or_default();
    let mut found = Vec::new();
    for device in &enumerator.get_device_collection(direction)? {
        let device = device?;
        found.push((device.get_id()?, device.get_friendlyname()?));
    }
    found.sort_by_key(|(id, _)| *id != default);
    Ok(found)
}

/// Everything that can be sent, except `all` and `window`.
pub fn list() -> Result<Vec<Named>> {
    let processes = Processes::list()?;
    let mut apps: Vec<Named> = programs(&processes)?
        .into_iter()
        .filter_map(|id| {
            Some((SoundSource::App(id.to_string()), program_label(processes.exe(id)?)))
        })
        .collect();
    apps.sort_by_key(|(_, label)| label.to_lowercase());
    let outputs = devices(Direction::Render)?;
    let mics = devices(Direction::Capture)?;
    let mics = mics.into_iter().map(|(id, label)| (SoundSource::Mic(id), label));
    let outputs = outputs.into_iter().map(|(id, label)| (SoundSource::Output(id), label));
    Ok(mics.chain(apps).chain(outputs).collect())
}

/// Finds the chosen sources on this computer. `window` is the process of the streamed window,
/// `launcher` is our own process that must not be heard.
pub fn find(
    wanted: &[(SoundSource, Volume)],
    window: Option<u32>,
    launcher: u32,
) -> Result<Vec<Input>> {
    for (i, (source, _)) in wanted.iter().enumerate() {
        if let Some((other, _)) = wanted[..i].iter().find(|(other, _)| other.overlaps(source)) {
            bail!(t!(
                "{other} and {source} contain the same sound, leave one of them",
                "{other} и {source} содержат один и тот же звук, оставь что-то одно"
            ));
        }
    }
    let processes = Processes::list()?;
    let mut inputs: Vec<Input> = Vec::new();
    for (source, volume) in wanted {
        // One name may mean several programs, then they share the volume.
        let mut add = |target, label: &str| {
            let gain = Gain::new(volume.clone());
            inputs.push(Input { target, label: label.to_owned(), gain });
        };
        match source {
            SoundSource::All => {
                add(Target::AllExcept(launcher), tr("all computer sounds", "все звуки компьютера"))
            }
            SoundSource::Window => {
                let id = window
                    .with_context(|| t!("no window is being streamed", "стрим идёт не из окна"))?;
                let (target, label) = program(&processes, id)?;
                add(target, &label);
            }
            SoundSource::App(name) => {
                for id in find_programs(&processes, name)? {
                    let (target, label) = program(&processes, id)?;
                    add(target, &label);
                }
            }
            SoundSource::Output(name) => {
                let (id, label) = find_device(Direction::Render, name)?;
                add(Target::Output(id), &label);
            }
            SoundSource::Mic(name) if name.is_empty() => {
                add(Target::Mic(String::new()), tr("microphone", "микрофон"));
            }
            SoundSource::Mic(name) => {
                let (id, label) = find_device(Direction::Capture, name)?;
                add(Target::Mic(id), &label);
            }
        }
    }

    // A program is captured together with those it started, so do not capture them again.
    let chosen = inputs.iter().map(|input| match input.target {
        Target::Program { id, .. } => Some(id),
        _ => None,
    });
    let chosen: Vec<_> = chosen.collect();
    let mut index = 0;
    inputs.retain(|input| {
        index += 1;
        let Target::Program { id, .. } = input.target else { return true };
        !chosen[..index - 1].contains(&Some(id))
            && !processes.ancestors(id).any(|id| chosen.contains(&Some(id)))
    });
    Ok(inputs)
}

fn program(processes: &Processes, id: u32) -> Result<(Target, String)> {
    let exe = processes.exe(id).with_context(|| {
        t!("the program with the chosen sound was closed", "программу с выбранным звуком закрыли")
    })?;
    Ok((Target::Program { id, exe: exe.to_owned() }, program_label(exe)))
}

/// Looks among the programs with sound first, then among all.
fn find_programs(processes: &Processes, name: &str) -> Result<Vec<u32>> {
    if let Ok(id) = name.parse() {
        return Ok(vec![id]);
    }
    let name = name.to_lowercase();
    let matching = |ids: Vec<u32>| -> Vec<String> {
        let exes = ids.iter().filter_map(|id| processes.exe(*id));
        let mut exes: Vec<_> =
            exes.filter(|exe| exe.to_lowercase().contains(&name)).map(str::to_owned).collect();
        exes.sort();
        exes.dedup();
        if let Some(exact) = exes.iter().find(|exe| program_label(exe).to_lowercase() == name) {
            return vec![exact.clone()];
        }
        exes
    };
    let mut found = matching(programs(processes)?);
    if found.is_empty() {
        found = matching(processes.0.keys().copied().collect());
    }
    match found.as_slice() {
        [] => bail!(t!(
            "no running program \"{name}\". To list all sounds run: framebeam sounds",
            "нет запущенной программы «{name}». Все звуки покажет команда: framebeam sounds"
        )),
        [exe] => Ok(processes.find(exe)),
        many => bail!(t!(
            "several programs match, be more specific:\n  {}",
            "подходит несколько программ, уточни название:\n  {}",
            many.join("\n  ")
        )),
    }
}

fn find_device(direction: Direction, name: &str) -> Result<(String, String)> {
    let mut found = devices(direction)?;
    if let Some(index) = found.iter().position(|(id, _)| id == name) {
        return Ok(found.swap_remove(index));
    }
    let text = name.to_lowercase();
    found.retain(|(_, label)| label.to_lowercase().contains(&text));
    ensure!(
        !found.is_empty(),
        "{}",
        t!(
            "no sound device \"{name}\". To list all sounds run: framebeam sounds",
            "нет звукового устройства «{name}». Все звуки покажет команда: framebeam sounds"
        )
    );
    let labels: Vec<_> = found.iter().map(|(_, label)| label.as_str()).collect();
    ensure!(
        found.len() == 1,
        "{}",
        t!(
            "several devices match, be more specific:\n  {}",
            "подходит несколько устройств, уточни название:\n  {}",
            labels.join("\n  ")
        )
    );
    Ok(found.remove(0))
}

/// Passes compressed sound to `sink` while the program runs.
pub fn run(mut inputs: Vec<Input>, mut sink: impl FnMut(Vec<u8>)) -> Result<()> {
    // One encoder for the whole time, so that packet numbers do not start over.
    let mut encoder = Encoder::new()?;
    if inputs.len() == 1 {
        // There is nothing to mix, so do not wait for anything.
        let input = inputs.remove(0);
        return input.capture_forever(|samples, captured| {
            sink(encoder.encode(samples, captured)?);
            Ok(())
        });
    }

    let slowest = inputs.iter().map(|input| input.target.delay()).max().unwrap_or(0);
    let mut mixer = Mixer::new(inputs.len(), slowest + CHUNK_DELAY);
    let (sender, receiver) = channel();
    for (index, input) in inputs.into_iter().enumerate() {
        let sender = sender.clone();
        spawn(tr("audio", "звук"), move || {
            input.capture_forever(|samples, captured| {
                Ok(sender.send((index, samples.to_vec(), captured))?)
            })
        });
    }
    loop {
        match receiver.recv_timeout(Duration::from_millis(5)) {
            Ok((index, samples, captured)) => mixer.push(index, &samples, captured, now()),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        while let Some((samples, captured)) = mixer.pop(now()) {
            sink(encoder.encode(&samples, captured)?);
        }
    }
}

impl Target {
    /// How late Windows delivers this sound.
    fn delay(&self) -> i64 {
        match self {
            Target::Program { .. } | Target::AllExcept(_) => PROGRAM_DELAY,
            Target::Output(_) | Target::Mic(_) => 0,
        }
    }

    fn open(&self) -> Result<AudioClient> {
        let device = |direction, id: &str| {
            let enumerator = DeviceEnumerator::new()?;
            let device = match id {
                "" => enumerator.get_default_device(direction),
                id => enumerator.get_device(id),
            };
            device?.get_iaudioclient()
        };
        Ok(match self {
            Target::Program { id, .. } => AudioClient::new_application_loopback_client(*id, true)?,
            Target::AllExcept(id) => AudioClient::new_application_loopback_client(*id, false)?,
            // A client of an output device opened for capture gives what the device plays.
            Target::Output(id) => device(Direction::Render, id)?,
            Target::Mic(id) => device(Direction::Capture, id)?,
        })
    }

    /// The program may have been restarted, then it has a new number.
    /// Returns false if it is not running now.
    fn refresh(&mut self) -> Result<bool> {
        let Target::Program { id, exe } = self else { return Ok(true) };
        let processes = Processes::list()?;
        if processes.exe(*id) == Some(exe) {
            return Ok(true);
        }
        let Some(found) = processes.find(exe).first().copied() else { return Ok(false) };
        *id = found;
        Ok(true)
    }
}

/// Tells when the last received sample was captured. The moment we got it is not good enough:
/// sometimes the sound comes late. But it never comes early, so we count samples
/// and trust the earliest arrivals.
#[derive(Default)]
struct Clock(Option<i64>);

impl Clock {
    fn advance(&mut self, samples: usize, now: i64) -> i64 {
        let passed = (samples * 10_000_000 / RATE) as i64;
        // The device clock may be slower than ours, so catch up with it by 0.05%.
        let expected = self.0.map_or(now, |last| last + passed + passed / 2000);
        // A long gap means that nothing was playing, so counting starts anew.
        let time = if now - expected > 600_000 { now } else { expected.min(now) };
        self.0 = Some(time);
        time
    }
}

impl Input {
    /// `deliver` gets `FRAME` numbers and the time when the last of them was captured.
    /// A stream without one of the sounds is still useful, so errors here do not stop it.
    fn capture_forever(mut self, mut deliver: impl FnMut(&[f32], i64) -> Result<()>) -> Result<()> {
        let mut reported = false;
        loop {
            if let Err(error) = self.capture(&mut deliver)
                && !reported
            {
                let label = &self.label;
                println!(
                    "{}",
                    t!(
                        "Sound is not being sent ({label}): {error:#}",
                        "Звук не передаётся ({label}): {error:#}"
                    )
                );
                reported = true;
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    }

    /// Returns when the program is closed.
    fn capture(&mut self, deliver: &mut impl FnMut(&[f32], i64) -> Result<()>) -> Result<()> {
        if !self.target.refresh()? {
            return Ok(());
        }
        let mut client = self.target.open()?;
        let format = WaveFormat::new(32, 32, SampleType::Float, RATE, CHANNELS, None);
        let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 };
        client.initialize_client(&format, Direction::Capture, mode, None).map_err(|error| {
            let denied = matches!(&error, wasapi::WasapiError::Windows(error) if error.code() == E_ACCESSDENIED);
            let error = anyhow::Error::from(error);
            if denied && matches!(self.target, Target::Mic(_)) {
                return error.context(t!(
                    "allow desktop apps to use the microphone in the Windows privacy settings",
                    "разреши классическим приложениям доступ к микрофону в параметрах конфиденциальности Windows"
                ));
            }
            error
        })?;
        let ready = client.set_get_eventhandle()?;
        let device = client.get_audiocaptureclient()?;
        client.start_stream()?;

        let delay = self.target.delay();
        let mut checked = Instant::now();
        let mut clock = Clock::default();
        let mut bytes = VecDeque::new();
        let mut samples = Vec::with_capacity(FRAME);
        loop {
            // If nothing is playing, there may be no events. This is not an error, keep waiting.
            let _ = ready.wait_for_event(1000);
            if checked.elapsed() > CHECK {
                checked = Instant::now();
                if let Target::Program { id, exe } = &self.target
                    && Processes::list()?.exe(*id) != Some(exe)
                {
                    return Ok(());
                }
            }
            let before = bytes.len();
            while device.get_next_packet_size()?.unwrap_or(0) > 0 {
                let before = bytes.len();
                let info = device.read_from_device_to_deque(&mut bytes)?;
                if info.flags.silent {
                    // By the Windows rules the contents of such a chunk must be treated as silence.
                    bytes.range_mut(before..).for_each(|byte| *byte = 0);
                }
            }
            let received = (bytes.len() - before) / size_of::<f32>() / CHANNELS;
            let captured = clock.advance(received, now()) - delay;
            while bytes.len() >= FRAME * size_of::<f32>() {
                samples.clear();
                samples.extend((0..FRAME).map(|_| {
                    let mut raw = [0; size_of::<f32>()];
                    raw.fill_with(|| bytes.pop_front().unwrap_or(0));
                    f32::from_le_bytes(raw)
                }));
                // Later sound is still in the queue, so this one is older by that much.
                let later = bytes.len() / size_of::<f32>() / CHANNELS;
                self.gain.apply(&mut samples);
                deliver(&samples, captured - (later * 10_000_000 / RATE) as i64)?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000;

    #[test]
    fn late_delivery_does_not_shift_the_time() {
        let mut clock = Clock::default();
        for step in 1..1000i64 {
            let time = step * 10 * MS;
            // Every tenth chunk is 9 ms late.
            let late = if step % 10 == 0 { 9 * MS } else { 0 };
            let captured = clock.advance(RATE / 100, time + late);
            assert!((captured - time).abs() < MS / 10, "off by {}", captured - time);
        }
    }

    #[test]
    fn clock_starts_anew_after_silence() {
        let mut clock = Clock::default();
        clock.advance(RATE / 100, 10 * MS);
        assert_eq!(clock.advance(RATE / 100, 5000 * MS), 5000 * MS);
    }
}
