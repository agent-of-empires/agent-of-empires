use crate::{SessionLookupError, SessionResponse};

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
