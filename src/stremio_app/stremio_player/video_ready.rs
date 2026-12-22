use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use flume::Sender;

use crate::stremio_app::{ipc::RPCResponse, stremio_player::PlayerResponse};

const MAX_TRACKED_ENTRIES: usize = 64;

#[derive(Debug, Default)]
pub struct VideoReadyState {
    next_load_id: u64,
    current_load_id: Option<u64>,
    unassigned_load_ids: VecDeque<u64>,
    entry_to_load: HashMap<i64, u64>,
    redirect_load_id: Option<u64>,
    active_entry_id: Option<i64>,
    active_load_id: Option<u64>,
    file_loaded_id: Option<u64>,
    ready_sent_id: Option<u64>,
}

impl VideoReadyState {
    pub fn begin_transition(&mut self, loads_file: bool) -> u64 {
        self.next_load_id += 1;
        let load_id = self.next_load_id;
        self.current_load_id = Some(load_id);
        self.file_loaded_id = None;
        self.ready_sent_id = None;
        self.redirect_load_id = None;
        if loads_file {
            self.unassigned_load_ids.push_back(load_id);
        } else {
            self.unassigned_load_ids.clear();
        }
        load_id
    }

    pub fn command_replied(
        &mut self,
        load_id: u64,
        entry_id: Option<i64>,
        succeeded: bool,
    ) -> bool {
        self.unassigned_load_ids.retain(|&id| id != load_id);
        if !succeeded {
            return self.current_load_id == Some(load_id);
        }

        if let Some(eid) = entry_id.filter(|&id| id > 0) {
            if self.active_entry_id == Some(eid) {
                self.active_load_id = Some(load_id);
            } else {
                if self.entry_to_load.len() >= MAX_TRACKED_ENTRIES {
                    let current = self.current_load_id;
                    let active = self.active_load_id;
                    self.entry_to_load
                        .retain(|_, &mut mapped| Some(mapped) == current || Some(mapped) == active);
                }
                self.entry_to_load.insert(eid, load_id);
            }
        } else if self.current_load_id == Some(load_id) && self.active_load_id != Some(load_id) {
            self.unassigned_load_ids.push_back(load_id);
        }

        false
    }

    pub fn start_file(&mut self, entry_id: Option<i64>) {
        let valid_entry = entry_id.filter(|&id| id > 0);
        self.active_entry_id = valid_entry;
        self.file_loaded_id = None;

        let matched = valid_entry
            .and_then(|eid| self.entry_to_load.remove(&eid))
            .or_else(|| self.redirect_load_id.take())
            .or_else(|| self.unassigned_load_ids.pop_front());

        if let Some(lid) = matched {
            self.unassigned_load_ids.retain(|&id| id != lid);
            if self.redirect_load_id == Some(lid) {
                self.redirect_load_id = None;
            }
        }

        self.active_load_id = matched;
    }

    pub fn end_file(
        &mut self,
        is_redirect: bool,
        entry_id: Option<i64>,
        insert_id: i64,
        insert_count: i32,
    ) -> bool {
        let valid_entry = entry_id.filter(|&id| id > 0);
        let ending_load = if valid_entry.is_some() && self.active_entry_id == valid_entry {
            if let Some(eid) = valid_entry {
                self.entry_to_load.remove(&eid);
            }
            self.active_load_id
        } else if let Some(eid) = valid_entry {
            self.entry_to_load.remove(&eid)
        } else {
            self.active_load_id
        };

        let is_current = match self.current_load_id {
            Some(cur) => ending_load == Some(cur),
            None => true,
        };

        if is_redirect {
            if is_current {
                if let Some(load_id) = ending_load {
                    if insert_id > 0 && insert_count > 0 {
                        for offset in 0..insert_count.min(MAX_TRACKED_ENTRIES as i32) {
                            self.entry_to_load
                                .insert(insert_id + i64::from(offset), load_id);
                        }
                    }
                    self.redirect_load_id = Some(load_id);
                }
            }
            self.file_loaded_id = None;
        } else if valid_entry.is_none() || self.active_entry_id == valid_entry {
            self.active_entry_id = None;
            self.active_load_id = None;
            self.file_loaded_id = None;
        }

        is_current
    }

    pub fn file_loaded(&mut self) {
        if self.active_load_id == self.current_load_id {
            self.file_loaded_id = self.active_load_id;
        }
    }

    pub fn playback_restarted(&mut self) -> Option<u64> {
        let load_id = self.current_load_id?;
        if self.file_loaded_id != Some(load_id) || self.ready_sent_id == Some(load_id) {
            return None;
        }
        self.ready_sent_id = Some(load_id);
        Some(load_id)
    }
}

pub type SharedVideoReadyState = Arc<Mutex<VideoReadyState>>;

pub fn video_ready_response(load_id: u64, ready: bool) -> String {
    RPCResponse::response_message(PlayerResponse::video_ready(load_id, ready).to_value())
}

pub fn send_video_ready(rpc_response_sender: &Sender<String>, load_id: u64, ready: bool) {
    if let Err(error) = rpc_response_sender.send(video_ready_response(load_id, ready)) {
        eprintln!("failed to send video readiness: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::VideoReadyState;

    #[test]
    fn ready_follows_file_loaded_restart_once() {
        let mut state = VideoReadyState::default();
        let load_id = state.begin_transition(true);
        state.start_file(None);
        assert_eq!(state.playback_restarted(), None);
        state.file_loaded();
        assert_eq!(state.playback_restarted(), Some(load_id));
        assert_eq!(state.playback_restarted(), None);
    }

    #[test]
    fn new_transition_ignores_previous_file_events() {
        let mut state = VideoReadyState::default();
        state.begin_transition(true);
        state.start_file(None);

        let current_load = state.begin_transition(true);
        state.file_loaded();
        assert_eq!(state.playback_restarted(), None);

        state.start_file(None);
        state.file_loaded();
        assert_eq!(state.playback_restarted(), Some(current_load));
    }

    #[test]
    fn stop_never_becomes_ready() {
        let mut state = VideoReadyState::default();
        state.begin_transition(false);
        state.file_loaded();
        assert_eq!(state.playback_restarted(), None);
    }

    #[test]
    fn stop_after_unstarted_loadfile_does_not_poison_next_load() {
        let mut state = VideoReadyState::default();
        state.begin_transition(true);
        state.begin_transition(false);

        let next_load = state.begin_transition(true);
        state.start_file(None);
        state.file_loaded();
        assert_eq!(state.playback_restarted(), Some(next_load));
    }

    #[test]
    fn coalesced_loadfile_replace_matches_by_playlist_entry_id() {
        let mut state = VideoReadyState::default();
        let first_load = state.begin_transition(true);
        let second_load = state.begin_transition(true);

        assert!(!state.command_replied(first_load, Some(101), true));
        assert!(!state.command_replied(second_load, Some(102), true));

        state.start_file(Some(102));
        state.file_loaded();
        assert_eq!(state.playback_restarted(), Some(second_load));
    }

    #[test]
    fn redirect_preserves_load_id_across_second_start_file() {
        let mut state = VideoReadyState::default();
        let load_id = state.begin_transition(true);
        assert!(!state.command_replied(load_id, Some(201), true));

        state.start_file(Some(201));
        assert!(state.end_file(true, Some(201), 202, 1));
        state.start_file(Some(202));
        state.file_loaded();
        assert_eq!(state.playback_restarted(), Some(load_id));
    }

    #[test]
    fn failed_loadfile_command_reports_error_and_does_not_poison_next_load() {
        let mut state = VideoReadyState::default();
        let bad_load = state.begin_transition(true);
        assert!(state.command_replied(bad_load, None, false));

        let stale_load = state.begin_transition(true);
        let good_load = state.begin_transition(true);
        assert!(!state.command_replied(stale_load, None, false));

        state.start_file(Some(301));
        assert!(!state.command_replied(good_load, Some(301), true));
        state.file_loaded();
        assert_eq!(state.playback_restarted(), Some(good_load));
    }

    #[test]
    fn stale_end_file_from_replaced_stream_reports_not_current() {
        let mut state = VideoReadyState::default();
        let first_load = state.begin_transition(true);
        assert!(!state.command_replied(first_load, Some(401), true));
        state.start_file(Some(401));

        let second_load = state.begin_transition(true);
        assert!(!state.end_file(false, Some(401), 0, 0));

        assert!(!state.command_replied(second_load, Some(402), true));
        state.start_file(Some(402));
        state.file_loaded();
        assert_eq!(state.playback_restarted(), Some(second_load));
    }
}
