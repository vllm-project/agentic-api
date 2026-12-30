//! The model works on the notes of one admitted store as if they were files. Only an admitted Sessions request can
//! bind these functions to a store.

use std::cmp::Reverse;

use serde::{Deserialize, Serialize};

use super::MemoryNote;
use crate::types::agent_sessions::SessionTurnIdentity;
use crate::types::agent_sessions::tools::AgentTool;
use crate::utils::common::deserialize_from_str;

#[derive(Clone, Debug)]
pub struct MemoryAccess {
    pub(crate) tenant: String,
    pub(crate) store: String,
}

impl MemoryAccess {
    pub(crate) fn for_turn(identity: &SessionTurnIdentity, tools: &[AgentTool]) -> Option<Self> {
        Some(Self {
            tenant: identity.tenant_id.clone(),
            store: AgentTool::memory(tools)?.store_id.clone()?,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum MemoryOperation {
    Search,
    List,
    ReadFile,
    WriteFile,
    AppendToFile,
}

impl MemoryOperation {
    pub(crate) const ALL: [Self; 5] = [
        Self::Search,
        Self::List,
        Self::ReadFile,
        Self::WriteFile,
        Self::AppendToFile,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Search => "notes.search",
            Self::List => "notes.list",
            Self::ReadFile => "notes.read_file",
            Self::WriteFile => "notes.write_file",
            Self::AppendToFile => "notes.append_to_file",
        }
    }

    pub(crate) fn parse(self, arguments: &str) -> Result<MemoryCall, &'static str> {
        let call = match self {
            Self::Search => deserialize_from_str(arguments).map(MemoryCall::Search),
            Self::List => deserialize_from_str(arguments).map(MemoryCall::List),
            Self::ReadFile => deserialize_from_str(arguments).map(MemoryCall::Read),
            Self::WriteFile => deserialize_from_str(arguments).map(MemoryCall::Write),
            Self::AppendToFile => deserialize_from_str(arguments).map(MemoryCall::Append),
        };
        call.map_err(|_| "Invalid memory arguments.")
    }
}

pub(crate) enum MemoryCall {
    Search(NoteSearch),
    List(NoteList),
    Read(NoteRead),
    Write(NoteWrite),
    Append(NoteWrite),
}

#[derive(Deserialize)]
pub(crate) struct NoteSearch {
    pub query: String,
    pub path_prefix: Option<String>,
    pub max_files: Option<usize>,
    pub max_matches_per_file: Option<usize>,
    pub recent_file_first: Option<bool>,
}

impl NoteSearch {
    /// The lines of `note` that contain the query, in any case.
    pub(crate) fn matches(&self, note: &MemoryNote) -> Option<(i64, NoteMatches)> {
        let query = self.query.to_lowercase();
        let lines = note.text().lines().enumerate();
        let found = lines.filter(|(_, line)| line.to_lowercase().contains(&query));
        let mut matches: Vec<_> = found.map(|(index, line)| (index + 1, line.to_owned())).collect();
        let match_count = matches.len();
        if match_count == 0 || !note.is_below(self.path_prefix.as_deref()) {
            return None;
        }
        matches.truncate(self.max_matches_per_file.unwrap_or(10));
        let path = note.path.clone();
        Some((
            note.updated_at,
            NoteMatches {
                path,
                matches,
                match_count,
            },
        ))
    }

    pub(crate) fn answer(&self, mut found: Vec<(i64, NoteMatches)>) -> MemoryAnswer {
        found.sort_by(|(_, a), (_, b)| a.path.cmp(&b.path));
        if self.recent_file_first.unwrap_or(true) {
            found.sort_by_key(|(updated_at, _)| Reverse(*updated_at));
        }
        found.truncate(self.max_files.unwrap_or(20));
        MemoryAnswer::Matches {
            returned_files: found.len(),
            results: found.into_iter().map(|(_, matches)| matches).collect(),
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NoteOrder {
    #[default]
    UpdatedAt,
    Name,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NoteDirection {
    Ascending,
    #[default]
    Descending,
}

#[derive(Deserialize)]
pub(crate) struct NoteList {
    pub prefix: Option<String>,
    pub max_results: Option<usize>,
    pub file_order_by: Option<NoteOrder>,
    pub file_order: Option<NoteDirection>,
}

impl NoteList {
    pub(crate) fn size(&self, note: &MemoryNote) -> Option<(i64, NoteSize)> {
        let size = NoteSize {
            path: note.path.clone(),
            n_lines: note.text().lines().count(),
            size_in_bytes: note.text().len(),
        };
        note.is_below(self.prefix.as_deref()).then_some((note.updated_at, size))
    }

    pub(crate) fn answer(&self, mut files: Vec<(i64, NoteSize)>) -> MemoryAnswer {
        files.sort_by(|(_, a), (_, b)| a.path.cmp(&b.path));
        if self.file_order_by.unwrap_or_default() == NoteOrder::UpdatedAt {
            files.sort_by_key(|(updated_at, _)| *updated_at);
        }
        if self.file_order.unwrap_or_default() == NoteDirection::Descending {
            files.reverse();
        }
        files.truncate(self.max_results.unwrap_or(100));
        MemoryAnswer::Files {
            returned_files: files.len(),
            files: files.into_iter().map(|(_, file)| file).collect(),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct NoteRead {
    pub path: String,
    /// Positive lines count from 1; negative lines count back from the end. The stop line is inclusive.
    pub start_line: Option<i64>,
    pub stop_line: Option<i64>,
}

impl NoteRead {
    pub(crate) fn answer(&self, note: &MemoryNote) -> Result<MemoryAnswer, String> {
        let count = i64::try_from(note.text().lines().count()).map_err(|_| "Note has too many lines.".to_owned())?;
        if count == 0 && self.start_line.is_none() && self.stop_line.is_none() {
            return Ok(MemoryAnswer::Text {
                text: String::new(),
                returned_lines: 0,
            });
        }
        let resolve = |line: i64| if line < 0 { count + line + 1 } else { line };
        let start = resolve(self.start_line.unwrap_or(1));
        let stop = resolve(self.stop_line.unwrap_or(count));
        if start < 1 {
            return Err("start_line must resolve to line 1 or later".into());
        }
        if stop < start {
            return Err("stop_line must resolve to a line at or after start_line".into());
        }
        let outside = || format!("Line range falls outside the note ({count} lines)");
        if start > count {
            return Err(outside());
        }
        let skipped = usize::try_from(start - 1).map_err(|_| outside())?;
        let stop = usize::try_from(stop.min(count)).map_err(|_| outside())?;
        let lines = note.text().split_inclusive('\n').take(stop);
        let lines: Vec<_> = lines.skip(skipped).collect();
        Ok(MemoryAnswer::Text {
            text: lines.concat(),
            returned_lines: lines.len(),
        })
    }
}

#[derive(Deserialize)]
pub(crate) struct NoteWrite {
    pub path: String,
    pub text: String,
}

impl NoteWrite {
    /// What the write changed, compared with the note that was there before.
    pub(crate) fn answer(self, before: Option<&MemoryNote>, after: &MemoryNote) -> MemoryAnswer {
        let old_line_count = before.map_or(0, |note| note.text().lines().count());
        let new_line_count = after.text().lines().count();
        MemoryAnswer::Written {
            path: self.path,
            old_line_count,
            new_line_count,
            line_delta: new_line_count.cast_signed() - old_line_count.cast_signed(),
            size_in_bytes: after.text().len(),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct NoteMatches {
    pub path: String,
    /// Line number and text.
    pub matches: Vec<(usize, String)>,
    pub match_count: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct NoteSize {
    pub path: String,
    pub n_lines: usize,
    pub size_in_bytes: usize,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum MemoryAnswer {
    Matches {
        results: Vec<NoteMatches>,
        returned_files: usize,
    },
    Files {
        files: Vec<NoteSize>,
        returned_files: usize,
    },
    Text {
        text: String,
        returned_lines: usize,
    },
    Written {
        path: String,
        old_line_count: usize,
        new_line_count: usize,
        line_delta: isize,
        size_in_bytes: usize,
    },
}

impl MemoryNote {
    fn text(&self) -> &str {
        self.content.as_deref().unwrap_or_default()
    }

    fn is_below(&self, prefix: Option<&str>) -> bool {
        self.path.starts_with(prefix.unwrap_or_default())
    }
}
