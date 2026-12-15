use std::{fmt, str::FromStr};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::name_component;

/// The release track a catalog lineage belongs to, such as `2027`. One
/// publisher can publish several tracks, each from its own repository; a
/// client follows exactly one per publisher.
///
/// Catalogs, images and configuration without a track follow `rolling`.
/// Fields that hold a followed track are left out for `rolling`
/// ([`Track::is_rolling`]), and a signed catalog root must be canonical, so
/// its `track` is never spelled `rolling`. A successor track may be.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct Track(Option<String>);

const ROLLING: &str = "rolling";
const TRACK_LIMIT: usize = 32;

impl Track {
    pub(crate) fn is_rolling(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn as_str(&self) -> &str {
        self.0.as_deref().unwrap_or(ROLLING)
    }
}

impl FromStr for Track {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> Result<Self> {
        ensure!(
            name.len() <= TRACK_LIMIT && name_component(name),
            "invalid track {name:?}"
        );
        Ok(Self((name != ROLLING).then(|| name.to_owned())))
    }
}

impl TryFrom<String> for Track {
    type Error = anyhow::Error;

    fn try_from(name: String) -> Result<Self> {
        name.parse()
    }
}

impl From<Track> for String {
    fn from(track: Track) -> Self {
        track.as_str().to_owned()
    }
}

impl fmt::Display for Track {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_is_the_default_track() -> Result<()> {
        assert_eq!("rolling".parse::<Track>()?, Track::default());
        assert_eq!("2027".parse::<Track>()?.as_str(), "2027");
        assert_eq!(
            serde_json::from_str::<Track>("\"rolling\"")?,
            Track::default()
        );
        assert_eq!(
            serde_json::to_string(&"2027".parse::<Track>()?)?,
            "\"2027\""
        );
        for invalid in ["", "Upper", "-lead", "a/b", &"x".repeat(33)] {
            assert!(invalid.parse::<Track>().is_err(), "{invalid:?}");
        }
        Ok(())
    }
}
