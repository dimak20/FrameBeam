//! Where the sound of a stream comes from. Several sources can be sent at once.

use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;

use crate::volume;

/// One source of sound, the way it is written after `--sound`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SoundSource {
    /// Everything the computer plays, except this program.
    All,
    /// The program whose window is being streamed.
    Window,
    /// A program: a part of its name or the process number.
    App(String),
    /// Everything that plays on one output device: a part of its name or its id.
    Output(String),
    /// A microphone: a part of its name or its id. Empty means the default one.
    Mic(String),
}

impl SoundSource {
    /// These two would send the same sound twice.
    pub fn overlaps(&self, other: &Self) -> bool {
        use SoundSource::*;
        match (self, other) {
            (Mic(_), _) | (_, Mic(_)) => false,
            (All, _) | (_, All) => true,
            (Output(_), Output(_)) => false,
            (Output(_), _) | (_, Output(_)) => true,
            _ => false,
        }
    }
}

impl fmt::Display for SoundSource {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            SoundSource::All => write!(f, "all"),
            SoundSource::Window => write!(f, "window"),
            SoundSource::App(name) => write!(f, "app:{name}"),
            SoundSource::Output(name) => write!(f, "output:{name}"),
            SoundSource::Mic(name) if name.is_empty() => write!(f, "mic"),
            SoundSource::Mic(name) => write!(f, "mic:{name}"),
        }
    }
}

impl FromStr for SoundSource {
    type Err = Infallible;

    /// A name without a prefix is a program: `--sound discord`.
    fn from_str(text: &str) -> Result<Self, Infallible> {
        let (kind, name) = text.split_once(':').unwrap_or((text, ""));
        let name = name.trim().to_owned();
        Ok(match kind.trim().to_lowercase().as_str() {
            "all" if name.is_empty() => SoundSource::All,
            "window" if name.is_empty() => SoundSource::Window,
            "mic" => SoundSource::Mic(name),
            "output" if !name.is_empty() => SoundSource::Output(name),
            "app" if !name.is_empty() => SoundSource::App(name),
            _ => SoundSource::App(text.trim().to_owned()),
        })
    }
}

/// A source and its volume in percent: `--sound mic=150`.
#[derive(Clone, Debug, PartialEq)]
pub struct Sound {
    pub source: SoundSource,
    pub volume: u32,
}

impl fmt::Display for Sound {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}={}", self.source, self.volume)
    }
}

impl FromStr for Sound {
    type Err = Infallible;

    fn from_str(text: &str) -> Result<Self, Infallible> {
        // Anything but a suitable number after `=` is a part of the name.
        let volume = text.rsplit_once('=').and_then(|(source, percent)| {
            let percent = percent.trim().parse().ok().filter(|percent| *percent <= volume::MAX)?;
            Some((source, percent))
        });
        let (source, volume) = volume.unwrap_or((text, 100));
        Ok(Self { source: source.parse()?, volume })
    }
}

/// A source together with its name for people.
pub type Named = (SoundSource, String);

/// Ticks or unticks a source. Those that contain the same sound are unticked,
/// otherwise the viewer would hear it twice.
pub fn toggle(selected: &mut Vec<Named>, source: &Named) {
    if selected.iter().any(|(other, _)| *other == source.0) {
        selected.retain(|(other, _)| *other != source.0);
    } else {
        selected.retain(|(other, _)| !other.overlaps(&source.0));
        selected.push(source.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> SoundSource {
        text.parse().unwrap()
    }

    #[test]
    fn sources_survive_the_command_line() {
        for text in
            ["all", "window", "mic", "mic:{0.0.1.00000000}.{ab-12}", "output:CABLE", "app:42"]
        {
            assert_eq!(parse(text).to_string(), text);
        }
        assert_eq!(parse("Mic: Blue Yeti "), SoundSource::Mic("Blue Yeti".into()));
        assert_eq!(parse("discord"), SoundSource::App("discord".into()));
    }

    #[test]
    fn volume_survives_the_command_line() {
        let parse = |text: &str| text.parse::<Sound>().unwrap();
        let mic = SoundSource::Mic("{0.0.1.00000000}.{ab-12}".into());
        let quiet = Sound { source: mic, volume: 35 };
        assert_eq!(parse(&quiet.to_string()), quiet);
        assert_eq!(parse("mic=150"), Sound { source: SoundSource::Mic("".into()), volume: 150 });
        assert_eq!(parse("all"), Sound { source: SoundSource::All, volume: 100 });
        assert_eq!(parse("app:a=b").source, SoundSource::App("a=b".into()));
        assert_eq!(parse("app:a=900").source, SoundSource::App("a=900".into()));
    }

    #[test]
    fn same_sound_is_not_selected_twice() {
        let mut selected = Vec::new();
        let mut click = |text: &str| {
            toggle(&mut selected, &(parse(text), String::new()));
            selected.iter().map(|(source, _)| source.to_string()).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(click("window"), "window");
        assert_eq!(click("mic"), "window mic");
        assert_eq!(click("app:discord"), "window mic app:discord");
        assert_eq!(click("all"), "mic all");
        assert_eq!(click("output:speakers"), "mic output:speakers");
        assert_eq!(click("mic:second"), "mic output:speakers mic:second");
        assert_eq!(click("window"), "mic mic:second window");
        assert_eq!(click("mic"), "mic:second window");
    }
}
