/// A small in-memory registry of named entries.
pub struct Registry {
    entries: Vec<(String, u32)>,
}

impl Registry {
    /// Returns the value stored under `key`, if any.
    pub fn lookup_entry(&self, key: &str) -> Option<u32> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| *v)
    }
}

fn alpha_helper() -> u32 {
    1
}

fn beta_helper() -> u32 {
    2
}
