//! Local connection identity before and after an assistance target is resolved.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Key {
    Device(String),
    Assistance(String),
}

pub(super) struct Session {
    pub key: Key,
    pub generation: u64,
    pub device_id: Option<String>,
    pub alias: String,
    pub handle: crate::session::controller::windows::ViewerHandle,
    pub closing: bool,
}
impl Session {
    fn current_device(&self) -> Option<String> {
        self.handle
            .info()
            .and_then(|info| info.target)
            .map(|target| target.device_id)
            .or_else(|| self.device_id.clone())
    }
    pub fn matches_device(&self, id: &str) -> bool {
        self.current_device().as_deref() == Some(id)
    }
    pub fn matches_key(&self, key: &Key) -> bool {
        match key {
            Key::Device(id) => self.matches_device(id),
            Key::Assistance(_) => {
                self.key == *key
                    && self
                        .device_id
                        .as_ref()
                        .is_none_or(|old| self.current_device().as_ref() == Some(old))
            }
        }
    }
}
#[derive(Default)]
pub(super) struct Registry {
    pub active: Vec<Session>,
    pub opening: std::collections::BTreeMap<Key, Pending>,
}
pub(super) struct Pending {
    generation: u64,
    cancelled: bool,
}
impl Registry {
    pub fn has_viewers(&self) -> bool {
        !self.active.is_empty() || !self.opening.is_empty()
    }
    pub fn begin(&mut self, key: Key, generation: u64) -> bool {
        if self.opening.contains_key(&key) || self.active.iter().any(|s| s.matches_key(&key)) {
            return false;
        }
        self.opening.insert(
            key,
            Pending {
                generation,
                cancelled: false,
            },
        );
        true
    }
    pub fn completed_open(&mut self, key: &Key, generation: u64) -> bool {
        if self
            .opening
            .get(key)
            .is_none_or(|pending| pending.generation != generation)
        {
            return false;
        }
        !self.opening.remove(key).unwrap().cancelled
    }
    pub fn for_device(&self, id: &str) -> Option<&Session> {
        self.active.iter().find(|s| s.matches_device(id))
    }
    pub fn waits_for_device(&self, id: &str) -> bool {
        self.active.iter().any(|s| s.matches_device(id))
            || self.opening.keys().any(|key| key.device() == Some(id))
    }
    pub fn stop_device(&mut self, id: &str) {
        for (key, pending) in &mut self.opening {
            if key.device() == Some(id) {
                pending.cancelled = true;
            }
        }
        for session in &mut self.active {
            if session.matches_device(id) {
                session.handle.request_close();
                session.closing = true;
            }
        }
    }
    pub fn stop_all(&mut self) {
        for pending in self.opening.values_mut() {
            pending.cancelled = true;
        }
        for session in &mut self.active {
            session.handle.request_close();
            session.closing = true;
        }
    }
    pub fn finished(
        &mut self,
    ) -> Vec<(
        u64,
        String,
        std::result::Result<crate::session::controller::windows::ViewerEnd, String>,
    )> {
        let mut finished = Vec::new();
        self.active.retain_mut(|session| {
            if let Some(target) = session.handle.info().and_then(|info| info.target) {
                if matches!(session.key, Key::Device(_))
                    || session
                        .device_id
                        .as_ref()
                        .is_some_and(|old| *old != target.device_id)
                {
                    session.key = Key::Device(target.device_id.clone());
                }
                session.device_id = Some(target.device_id);
                session.alias = target.alias;
            }
            if let Some(result) = session.handle.result() {
                finished.push((session.generation, session.alias.clone(), result));
                false
            } else {
                true
            }
        });
        finished
    }
}
impl Key {
    pub fn new(
        device: Option<&str>,
        assist: Option<&crate::account::assist::AssistRequest>,
    ) -> Option<Self> {
        device
            .map(|id| Self::Device(id.to_owned()))
            .or_else(|| assist.map(|a| Self::Assistance(a.connect_id.clone())))
    }
    pub fn device(&self) -> Option<&str> {
        match self {
            Self::Device(id) => Some(id),
            Self::Assistance(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_device_ignores_unresolved_assistance_opening() {
        let mut registry = Registry::default();
        assert!(registry.begin(Key::Assistance("assist-1".to_owned()), 1));
        assert!(!registry.waits_for_device("dev-1"));

        assert!(registry.begin(Key::Device("dev-1".to_owned()), 2));
        assert!(registry.waits_for_device("dev-1"));
        assert!(!registry.waits_for_device("dev-2"));
    }
}
