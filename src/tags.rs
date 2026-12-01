use serde::{Deserialize, Serialize};

/// Tag values bigger than this are skipped.
pub const TAG_LIMIT: usize = 4 * 1024;

/// The tags read from one file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SongTags {
    pub title: Option<String>,
    pub artists: Vec<String>,
    /// `ARTISTS` values.
    pub artists_tag: Vec<String>,
    pub album_artists: Vec<String>,
    pub album: Option<String>,
    pub track: u16,
    pub disc: u16,
    /// See [`Years`].
    pub year: u16,
    /// A compilation flag tag (`TCMP`, `cpil`, `COMPILATION=1`).
    pub compilation: bool,
}

/// The year candidates a file can carry. The first present one in this order wins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Years {
    pub release: u16,
    pub recording: u16,
    pub original_release: u16,
    pub original_recording: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum YearKind {
    Release,
    Recording,
    OriginalRelease,
    OriginalRecording,
}

impl Years {
    /// Records a date or year tag's value, if it starts with a year and nothing of this kind was
    /// seen yet.
    pub fn add(&mut self, kind: YearKind, value: &str) {
        let slot = match kind {
            YearKind::Release => &mut self.release,
            YearKind::Recording => &mut self.recording,
            YearKind::OriginalRelease => &mut self.original_release,
            YearKind::OriginalRecording => &mut self.original_recording,
        };
        if *slot == 0
            && let Some(y) = year_from_date(value)
        {
            *slot = y;
        }
    }

    /// Records a year tag's value, if it's non-zero and nothing of this kind was seen yet.
    pub const fn add_year(&mut self, kind: YearKind, year: u16) {
        let slot = match kind {
            YearKind::Release => &mut self.release,
            YearKind::Recording => &mut self.recording,
            YearKind::OriginalRelease => &mut self.original_release,
            YearKind::OriginalRecording => &mut self.original_recording,
        };
        if *slot == 0 {
            *slot = year;
        }
    }

    /// The year to store, or 0.
    #[must_use]
    pub fn resolve(&self) -> u16 {
        [
            self.release,
            self.recording,
            self.original_release,
            self.original_recording,
        ]
        .into_iter()
        .find(|&y| y != 0)
        .unwrap_or(0)
    }
}

/// The year a date starts with: its first four characters, if they're digits and not 0000.
/// Covers "2025", "2025-10-31" and yt-dlp's "20251031".
#[must_use]
pub fn year_from_date(s: &str) -> Option<u16> {
    let b = s.trim().as_bytes();
    let digits = b.get(..4)?;
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let y = digits
        .iter()
        .fold(0u16, |n, d| n * 10 + u16::from(d - b'0'));
    (y != 0).then_some(y)
}

/// A track or disc number: "3", " 03 " and "3/12" all give 3. 0 if there's none.
#[must_use]
pub fn parse_number(s: &str) -> u16 {
    let s = s.trim();
    let n = s.split('/').next().unwrap_or("").trim();
    n.parse::<u32>()
        .map_or(0, |v| u16::try_from(v).unwrap_or(0))
}

/// A flag tag such as `TCMP` or `COMPILATION`: "1" (or any non-zero number) is set.
#[must_use]
pub fn parse_flag(s: &str) -> bool {
    s.trim().parse::<u32>().is_ok_and(|v| v != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn years() {
        assert_eq!(year_from_date("20251031"), Some(2025));
        assert_eq!(year_from_date("2025-10-31"), Some(2025));
        assert_eq!(year_from_date(" 1999"), Some(1999));
        assert_eq!(year_from_date("99"), None);
        assert_eq!(year_from_date("0000"), None);
        assert_eq!(year_from_date("Oct 2025"), None);
        let mut y = Years::default();
        y.add(YearKind::OriginalRelease, "1970");
        y.add(YearKind::Recording, "1980-01-01");
        y.add(YearKind::Recording, "1990");
        assert_eq!(y.resolve(), 1980);
        y.add(YearKind::Release, "2000");
        assert_eq!(y.resolve(), 2000);
    }

    #[test]
    fn numbers() {
        assert_eq!(parse_number(" 3/12"), 3);
        assert_eq!(parse_number("03"), 3);
        assert_eq!(parse_number(""), 0);
        assert_eq!(parse_number("A1"), 0);
        assert_eq!(parse_number("70000"), 0);
        assert!(parse_flag("1"));
        assert!(!parse_flag("0"));
        assert!(!parse_flag("yes"));
    }
}
