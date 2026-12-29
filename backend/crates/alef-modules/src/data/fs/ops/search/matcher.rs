// SPDX-License-Identifier: MIT OR Apache-2.0
//! What a query asks of a name, of the content and of the times of an entry.
use std::{
    io::{self, BufRead, BufReader, Read},
    time::SystemTime,
};

use alef_core::AlefError;
use regex::{Regex, RegexBuilder};

use super::{super::super::meta::fault::invalid, Kind, Pattern, Query, Span};

/// How many hits end a search that names no limit, and the most it may name.
const LIMIT: u32 = 10_000;
const MOST: u32 = 100_000;
/// A file with a zero byte this early is taken for a binary one.
const PROBE: usize = 8 * 1024;
/// The characters of a found line before the match, and all of them.
const BEFORE: usize = 60;
const SNIPPET: usize = 200;

/// The compiled form of a [`Query`].
#[derive(Debug)]
pub(super) struct Matcher {
    name: Option<Regex>,
    content: Option<Regex>,
    modified: Option<Span>,
    created: Option<Span>,
    accessed: Option<Span>,
    pub hidden: bool,
    pub limit: usize,
}

/// Whether the time lies in the span; a disk that keeps no such time matches no span.
fn within(span: Option<Span>, time: Option<f64>) -> bool {
    let Some(span) = span else {
        return true;
    };
    time.is_some_and(|time| {
        span.from.is_none_or(|from| time >= from) && span.to.is_none_or(|to| time <= to)
    })
}

/// A mask as a regular expression.
fn translate(mask: &str) -> String {
    let mut out = String::new();
    let mut plain = [0; 4];
    for letter in mask.chars() {
        match letter {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            other => out.push_str(&regex::escape(other.encode_utf8(&mut plain))),
        }
    }
    out
}

/// The expression of a pattern; `whole` for a name, which a mask covers from end to end.
fn compile(pattern: Option<&Pattern>, whole: bool) -> Result<Option<Regex>, AlefError> {
    let Some(pattern) = pattern.filter(|pattern| !pattern.text.is_empty()) else {
        return Ok(None);
    };
    let expression = match pattern.kind {
        Kind::Text => regex::escape(&pattern.text),
        Kind::Regex => pattern.text.clone(),
        Kind::Mask if whole => {
            let masks: Vec<String> = pattern
                .text
                .split(';')
                .map(str::trim)
                .filter(|mask| !mask.is_empty())
                .map(translate)
                .collect();
            format!("^(?:{})$", masks.join("|"))
        }
        Kind::Mask => translate(&pattern.text),
    };
    RegexBuilder::new(&expression)
        .case_insensitive(!pattern.case_sensitive)
        .build()
        .map(Some)
        .map_err(|error| invalid(&format!("bad pattern: {error}")))
}

impl Matcher {
    pub fn new(query: &Query) -> Result<Self, AlefError> {
        Ok(Self {
            name: compile(query.name.as_ref(), true)?,
            content: compile(query.content.as_ref(), false)?,
            modified: query.modified,
            created: query.created,
            accessed: query.accessed,
            hidden: query.hidden,
            limit: query.limit.unwrap_or(LIMIT).clamp(1, MOST) as usize,
        })
    }

    pub fn name(&self, name: &str) -> bool {
        self.name
            .as_ref()
            .is_none_or(|name_is| name_is.is_match(name))
    }

    /// Whether the times fit; `times` reads creation and access only when the query asks for them.
    pub fn times(
        &self,
        modified: Option<f64>,
        times: impl FnOnce() -> (Option<SystemTime>, Option<SystemTime>),
    ) -> bool {
        if !within(self.modified, modified) {
            return false;
        }
        if self.created.is_none() && self.accessed.is_none() {
            return true;
        }
        let (created, accessed) = times();
        let millis = |time: Option<SystemTime>| {
            time.and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|since| since.as_millis() as f64)
        };
        within(self.created, millis(created)) && within(self.accessed, millis(accessed))
    }

    /// Whether the query looks into files.
    pub fn reads(&self) -> bool {
        self.content.is_some()
    }

    /// The first line of the text that matches: its number from 1 and the part around the match.
    /// UTF-8 and UTF-16 with a mark are read; a binary file holds no lines.
    pub fn line(&self, file: impl Read) -> io::Result<Option<(u32, String)>> {
        let Some(content) = &self.content else {
            return Ok(None);
        };
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let head = reader.fill_buf()?;
        let wide = match head {
            [0xFF, 0xFE, ..] => Some(u16::from_le_bytes as fn([u8; 2]) -> u16),
            [0xFE, 0xFF, ..] => Some(u16::from_be_bytes as fn([u8; 2]) -> u16),
            _ => None,
        };
        if let Some(unit) = wide {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes)?;
            let units = bytes[2..]
                .chunks_exact(2)
                .map(|pair| unit([pair[0], pair[1]]));
            let text: String = char::decode_utf16(units)
                .map(|letter| letter.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect();
            let found = text.lines().zip(1..);
            return Ok(found
                .filter_map(|(line, number)| snippet(content, line).map(|part| (number, part)))
                .next());
        }
        if head[..head.len().min(PROBE)].contains(&0) {
            return Ok(None);
        }
        let mut raw = Vec::new();
        for number in 1.. {
            raw.clear();
            if reader.read_until(b'\n', &mut raw)? == 0 {
                break;
            }
            let text = String::from_utf8_lossy(&raw);
            let line = text.trim_end_matches(['\n', '\r']);
            let line = line.strip_prefix('\u{feff}').unwrap_or(line);
            if let Some(part) = snippet(content, line) {
                return Ok(Some((number, part)));
            }
        }
        Ok(None)
    }
}

/// The part of the line around the first match.
fn snippet(content: &Regex, line: &str) -> Option<String> {
    let found = content.find(line)?;
    let before = line[..found.start()].chars().count();
    let part: String = line
        .chars()
        .skip(before.saturating_sub(BEFORE))
        .take(SNIPPET)
        .collect();
    Some(part.trim().to_owned())
}
