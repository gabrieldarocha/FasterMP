//! Shared player data as this game knows it: what the server's scripts
//! keep on players (`player_data.set` there), sent as event [`EVENT`], for
//! the client scripts' `player_data.get(id, key)` and `player_data` event.
//! A key the server keeps private reaches only its owner's game, so this
//! holds only what this player may see.
//!
//! Forgotten when the connection ends: the server sends everything again
//! when the player is back in.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value as Json;

/// The server's event; resources never hear it as such.
pub const EVENT: &str = "sixm:pdata";
/// Most players and most keys on one player kept here: the server keeps
/// fewer; this only bounds what a wrong server could send.
const MOST_PLAYERS: usize = 1024;
const MOST_KEYS: usize = 64;
const LONGEST_KEY: usize = 64;

#[derive(Default)]
pub struct Known {
    players: HashMap<u32, BTreeMap<String, Json>>,
}

impl Known {
    /// Takes one [`EVENT`] from the server: the changes it made, as
    /// (player, key, value) with null for a removal.
    pub fn apply(&mut self, args: &[Json]) -> Vec<(u32, String, Json)> {
        let id = args.get(1).and_then(Json::as_u64).and_then(|n| u32::try_from(n).ok());
        match (args.first().and_then(Json::as_str), id) {
            (Some("set"), Some(id)) if args.len() == 4 => {
                let Some(key) = args[2].as_str().filter(|k| !k.is_empty() && k.len() <= LONGEST_KEY) else { return Vec::new() };
                let value = args[3].clone();
                if value.is_null() {
                    let Some(bag) = self.players.get_mut(&id) else { return Vec::new() };
                    if bag.remove(key).is_none() {
                        return Vec::new();
                    }
                    if bag.is_empty() {
                        self.players.remove(&id);
                    }
                } else {
                    if !self.players.contains_key(&id) && self.players.len() >= MOST_PLAYERS {
                        return Vec::new();
                    }
                    let bag = self.players.entry(id).or_default();
                    if !bag.contains_key(key) && bag.len() >= MOST_KEYS {
                        return Vec::new();
                    }
                    if bag.get(key) == Some(&value) {
                        return Vec::new();
                    }
                    bag.insert(key.to_owned(), value.clone());
                }
                vec![(id, key.to_owned(), value)]
            }
            (Some("gone"), Some(id)) => {
                self.players.remove(&id);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// `key`'s value on player `id`, as this game knows it.
    pub fn get(&self, id: u32, key: &str) -> Option<&Json> {
        self.players.get(&id)?.get(key)
    }

    /// The connection ended: nothing known holds any more.
    pub fn clear(&mut self) {
        self.players.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sets_removals_and_leavers() {
        let mut k = Known::default();
        assert_eq!(k.apply(&[json!("set"), json!(4), json!("job"), json!("taxi")]), [(4, "job".into(), json!("taxi"))]);
        assert!(k.apply(&[json!("set"), json!(4), json!("job"), json!("taxi")]).is_empty(), "the same again is no change");
        assert_eq!(k.get(4, "job"), Some(&json!("taxi")));
        assert_eq!(k.apply(&[json!("set"), json!(4), json!("job"), Json::Null]), [(4, "job".into(), Json::Null)]);
        assert_eq!(k.get(4, "job"), None);
        assert!(k.apply(&[json!("set"), json!(4), json!("job"), Json::Null]).is_empty());
        k.apply(&[json!("set"), json!(5), json!("rank"), json!(2)]);
        k.apply(&[json!("gone"), json!(5)]);
        assert_eq!(k.get(5, "rank"), None);
        k.apply(&[json!("set"), json!(6), json!("rank"), json!(2)]);
        k.clear();
        assert_eq!(k.get(6, "rank"), None);
    }

    #[test]
    fn what_is_not_player_data_is_ignored_and_memory_is_bounded() {
        let mut k = Known::default();
        for bad in [
            vec![],
            vec![json!("set"), json!(-1), json!("k"), json!(1)],
            vec![json!("set"), json!(1), json!(""), json!(1)],
            vec![json!("set"), json!(1), json!(2), json!(1)],
            vec![json!("set"), json!(1), json!("k")],
            vec![json!("what"), json!(1)],
        ] {
            assert!(k.apply(&bad).is_empty(), "{bad:?}");
        }
        for i in 0..MOST_KEYS + 5 {
            k.apply(&[json!("set"), json!(1), json!(format!("k{i}")), json!(i)]);
        }
        assert_eq!(k.players[&1].len(), MOST_KEYS);
        for id in 0..MOST_PLAYERS as u32 + 5 {
            k.apply(&[json!("set"), json!(id + 10), json!("k"), json!(1)]);
        }
        assert_eq!(k.players.len(), MOST_PLAYERS);
    }
}
