use std::{borrow::Cow, fmt};

use crate::{SessionLookupError, SessionResponse};

impl SessionLookupError {
    /// Format the refusal for the identifier the caller tried to resolve.
    pub fn display_for<'a>(&'a self, identifier: &'a str) -> impl fmt::Display + 'a {
        SessionLookupMessage {
            error: self,
            identifier,
        }
    }
}

struct SessionLookupMessage<'a> {
    error: &'a SessionLookupError,
    identifier: &'a str,
}

impl fmt::Display for SessionLookupMessage<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.error {
            SessionLookupError::NotFound => {
                write!(f, "Session not found: {}", printable(self.identifier))
            }
            SessionLookupError::ProfileNotFound(profile) => {
                write!(f, "Profile '{}' does not exist", printable(profile))
            }
            SessionLookupError::Ambiguous { count, candidates } => {
                let mut lines: Vec<_> = candidates
                    .iter()
                    .map(|(id, title)| format!("  {} ({})", printable(id), printable(title)))
                    .collect();
                lines.sort_unstable();
                writeln!(
                    f,
                    "Ambiguous session identifier {:?} matches {} sessions:",
                    self.identifier, count
                )?;
                let omitted = count.saturating_sub(lines.len());
                for line in lines {
                    writeln!(f, "{line}")?;
                }
                if omitted > 0 {
                    writeln!(f, "  ({omitted} more)")?;
                }
                f.write_str("Use a longer prefix or the full ID.")
            }
        }
    }
}

fn printable(text: &str) -> Cow<'_, str> {
    if text.chars().any(char::is_control) {
        Cow::Owned(text.chars().filter(|ch| !ch.is_control()).collect())
    } else {
        Cow::Borrowed(text)
    }
}

/// Fields used to resolve a session identifier.
pub trait SessionRef {
    fn id(&self) -> &str;
    fn title(&self) -> &str;
    fn project_path(&self) -> &str;
}

impl<T: SessionRef + ?Sized> SessionRef for &T {
    fn id(&self) -> &str {
        T::id(self)
    }

    fn title(&self) -> &str {
        T::title(self)
    }

    fn project_path(&self) -> &str {
        T::project_path(self)
    }
}

impl SessionRef for SessionResponse {
    fn id(&self) -> &str {
        &self.id
    }

    fn title(&self) -> &str {
        &self.title
    }

    fn project_path(&self) -> &str {
        &self.project_path
    }
}

/// Resolve an identifier against caller-scoped rows: exact ID, unique ID prefix,
/// exact title, then exact project path.
pub fn lookup_session<'a, S: SessionRef + 'a>(
    identifier: &str,
    mut rows: impl Iterator<Item = (usize, &'a S)> + Clone,
) -> Result<(usize, &'a S), SessionLookupError> {
    if let Some(inst) = rows.clone().find(|(_, row)| row.id() == identifier) {
        return Ok(inst);
    }

    let mut prefixes = rows
        .clone()
        .filter(|(_, row)| row.id().starts_with(identifier));
    if let Some(first) = prefixes.next() {
        let Some(second) = prefixes.next() else {
            return Ok(first);
        };
        let candidates: Vec<_> = [first, second]
            .into_iter()
            .chain(prefixes)
            .map(|(_, row)| (row.id().into(), row.title().into()))
            .collect();
        return Err(SessionLookupError::Ambiguous {
            count: candidates.len(),
            candidates,
        });
    }

    if let Some(inst) = rows.clone().find(|(_, row)| row.title() == identifier) {
        return Ok(inst);
    }

    if let Some(inst) = rows.find(|(_, row)| row.project_path() == identifier) {
        return Ok(inst);
    }

    Err(SessionLookupError::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_messages_keep_selector_context_and_omit_control_characters() {
        let cases = [
            (SessionLookupError::NotFound, "Session not found: pick"),
            (
                SessionLookupError::ProfileNotFound("wo\nrk".into()),
                "Profile 'work' does not exist",
            ),
            (
                SessionLookupError::Ambiguous {
                    count: 3,
                    candidates: vec![
                        ("pick-z".into(), "last".into()),
                        ("pick-a".into(), "fi\x1brst".into()),
                    ],
                },
                "Ambiguous session identifier \"pi\\tck\" matches 3 sessions:\n  pick-a (first)\n  pick-z (last)\n  (1 more)\nUse a longer prefix or the full ID.",
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.display_for("pi\tck").to_string(), expected);
        }
    }
}
