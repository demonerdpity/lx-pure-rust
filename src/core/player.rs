use rand::Rng;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::models::{PlayMode, Track};
use super::range_stream::HttpRangeStream;
use crate::native::audio::NativeAudioPlayer;

#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackSnapshot {
    pub current_track: Option<Track>,
    pub is_playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub queue_len: usize,
    pub current_index: Option<usize>,
    pub error: Option<String>,
}

pub struct PlaybackController {
    player: Option<NativeAudioPlayer>,
    silent: bool,
    queue: Vec<Track>,
    current_index: Option<usize>,
    /// Index of the track pre-armed in the native gapless engine, if any.
    queued_next: Option<usize>,
    play_mode: PlayMode,
    volume: f32,
    is_playing: bool,
    duration_ms: u64,
    last_position_ms: u64,
    last_error: Option<String>,
    pending_online_index: Option<usize>,
}

impl PlaybackController {
    pub fn new(silent: bool, volume: f32, play_mode: PlayMode) -> Self {
        Self {
            player: None,
            silent,
            queue: Vec::new(),
            current_index: None,
            queued_next: None,
            play_mode,
            volume: volume.clamp(0.0, 1.0),
            is_playing: false,
            duration_ms: 0,
            last_position_ms: 0,
            last_error: None,
            pending_online_index: None,
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        if let Some(player) = self.player.as_mut() {
            player.set_volume(self.volume);
        }
    }

    pub fn set_play_mode(&mut self, mode: PlayMode) {
        if self.play_mode == mode {
            return;
        }
        self.play_mode = mode;
        // Re-arm the gapless next track so the new mode takes effect at the boundary.
        if self.is_playing && self.queued_next.is_some() {
            let cancelled = self.player.as_mut().is_some_and(|player| player.cancel_queue());
            if cancelled {
                self.queued_next = None;
                self.queued_next = self.arm_queued_next();
            }
        }
    }

    /// Replaces the queue and starts playing at `start_index` (clamped to the queue).
    pub fn play_queue(&mut self, queue: Vec<Track>, start_index: usize) -> Option<Track> {
        if queue.is_empty() {
            self.clear_queue();
            return None;
        }
        let index = start_index.min(queue.len() - 1);
        self.queue = queue;
        self.current_index = None;
        self.queued_next = None;
        self.last_position_ms = 0;
        self.open_and_play(index)
    }

    pub fn pause(&mut self) {
        if self.is_playing {
            if let Some(player) = self.player.as_mut() {
                player.pause();
            }
            self.is_playing = false;
        }
    }

    pub fn clear_queue(&mut self) {
        if let Some(player) = self.player.as_mut() {
            player.pause();
            player.unload();
        }
        self.queue.clear();
        self.current_index = None;
        self.queued_next = None;
        self.pending_online_index = None;
        self.is_playing = false;
        self.duration_ms = 0;
        self.last_position_ms = 0;
    }

    /// Returns `true` when playback is running afterwards.
    pub fn toggle_play_pause(&mut self) -> bool {
        if self.current_index.is_none() || self.queue.is_empty() {
            return false;
        }
        if self.is_playing {
            if let Some(player) = self.player.as_mut() {
                player.pause();
            }
            self.is_playing = false;
            return false;
        }
        let launched = if let Err(err) = self.take_player_or_init() {
            Err(err)
        } else {
            self.player
                .as_mut()
                .expect("player initialized")
                .play()
                .map_err(|e| format!("{e:#}"))
        };
        match launched {
            Ok(()) => {
                self.is_playing = true;
                self.last_error = None;
                true
            }
            Err(err) => {
                self.last_error = Some(err);
                false
            }
        }
    }

    /// Advances according to the play mode and starts the target track.
    #[allow(dead_code)]
    pub fn next(&mut self) -> Option<Track> {
        let target = self.current_index.and_then(|index| self.next_index_for(index));
        let Some(target) = target else {
            return None;
        };
        self.open_and_play(target)
    }

    /// Restarts the current track when past 3 seconds, otherwise moves to the previous track.
    #[allow(dead_code)]
    pub fn prev(&mut self) -> Option<Track> {
        let Some(index) = self.current_index else {
            return None;
        };
        if self.position_ms() > 3_000 {
            return self.open_and_play(index);
        }
        let target = self.step_index(index, false)?;
        self.open_and_play(target)
    }

    pub fn seek_ms(&mut self, ms: u64) {
        let target = if self.duration_ms > 0 {
            ms.min(self.duration_ms)
        } else {
            ms
        };
        let Some(player) = self.player.as_mut() else {
            return;
        };
        match player.seek_ms(target as i64) {
            Ok(()) => {
                self.last_position_ms = target;
                self.last_error = None;
            }
            Err(err) => self.last_error = Some(format!("{err:#}")),
        }
    }

    /// Polls the native engine; returns the latest snapshot plus a track when playback
    /// advanced to a new track (gapless handoff or end-of-track auto-advance).
    pub fn poll(&mut self) -> (PlaybackSnapshot, Option<Track>) {
        let (rerouted, ended, position_ms, live_duration_ms) = match self.player.as_ref() {
            Some(player) => (
                player.output_rerouted(),
                self.is_playing && player.ended(),
                player.position_ms().max(0) as u64,
                player.duration_ms().max(0) as u64,
            ),
            None => (false, false, 0, 0),
        };

        let mut advanced = None;
        if rerouted {
            if let Some(player) = self.player.as_mut() {
                player.pause();
            }
            self.is_playing = false;
        } else if ended {
            self.queued_next = None;
            advanced = self.advance_after_end();
        } else if self.is_playing
            && self.queued_next.is_some()
            && self.gapless_handoff_detected(position_ms, live_duration_ms)
        {
            advanced = self.adopt_gapless_handoff(position_ms, live_duration_ms);
        }
        if advanced.is_none() {
            self.last_position_ms = position_ms;
        }
        (self.snapshot(), advanced)
    }

    pub fn queue(&self) -> &[Track] {
        &self.queue
    }

    /// Replaces the queue while an online track is being resolved asynchronously.
    pub fn set_queue_pending(&mut self, queue: Vec<Track>, index: usize) {
        if let Some(player) = self.player.as_mut() {
            player.pause();
            player.unload();
        }
        self.queue = queue;
        self.current_index = if self.queue.is_empty() {
            None
        } else {
            Some(index.min(self.queue.len() - 1))
        };
        self.queued_next = None;
        self.pending_online_index = None;
        self.is_playing = false;
        self.duration_ms = self
            .current_index
            .and_then(|i| self.queue.get(i))
            .map_or(0, |t| t.duration_ms);
        self.last_position_ms = 0;
        self.last_error = None;
    }

    /// Updates a queue entry (e.g. after resolving an online stream URL) and starts playing it.
    pub fn play_resolved_at(&mut self, index: usize, track: Track) -> Option<Track> {
        if let Some(slot) = self.queue.get_mut(index) {
            *slot = track;
        } else {
            return None;
        }
        self.pending_online_index = None;
        self.open_and_play(index)
    }

    /// Plays an online track directly through an aligned HTTP range stream.
    pub fn play_resolved_range_at(
        &mut self,
        index: usize,
        track: Track,
        stream: Arc<HttpRangeStream>,
    ) -> Option<Track> {
        if let Some(slot) = self.queue.get_mut(index) {
            *slot = track.clone();
        } else {
            return None;
        }
        self.pending_online_index = None;
        let started = (|| -> Result<u64, String> {
            self.take_player_or_init()?;
            let player = self.player.as_mut().expect("player initialized");
            let opened_ms = player.open_range(stream).map_err(|e| format!("{e:#}"))?;
            player.play().map_err(|e| format!("{e:#}"))?;
            Ok(opened_ms.max(0) as u64)
        })();
        match started {
            Ok(opened_ms) => {
                self.current_index = Some(index);
                self.queued_next = None;
                self.last_position_ms = 0;
                self.duration_ms = if opened_ms > 0 {
                    opened_ms
                } else {
                    track.duration_ms
                };
                self.is_playing = true;
                self.last_error = None;
                Some(track)
            }
            Err(err) => self.fail_playback(err),
        }
    }

    /// Consumes a deferred online-track advance triggered when the previous track ended.
    pub fn take_pending_online(&mut self) -> Option<(usize, Track)> {
        let index = self.pending_online_index.take()?;
        let track = self.queue.get(index)?.clone();
        Some((index, track))
    }

    pub fn peek_next(&self) -> Option<(usize, Track)> {
        let index = self.current_index.and_then(|i| self.next_index_for(i))?;
        Some((index, self.queue.get(index)?.clone()))
    }

    pub fn peek_prev(&self) -> Option<(usize, Track)> {
        let index = self.current_index?;
        if self.position_ms() > 3_000 {
            return Some((index, self.queue.get(index)?.clone()));
        }
        let target = self.step_index(index, false)?;
        Some((target, self.queue.get(target)?.clone()))
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        let (position_ms, live_duration_ms) = match self.player.as_ref() {
            Some(player) => (
                player.position_ms().max(0) as u64,
                player.duration_ms().max(0) as u64,
            ),
            None => (0, 0),
        };
        PlaybackSnapshot {
            current_track: self.current_index.and_then(|i| self.queue.get(i).cloned()),
            is_playing: self.is_playing,
            position_ms,
            duration_ms: if live_duration_ms > 0 {
                live_duration_ms
            } else {
                self.duration_ms
            },
            queue_len: self.queue.len(),
            current_index: self.current_index,
            error: self.last_error.clone(),
        }
    }

    fn position_ms(&self) -> u64 {
        self.player
            .as_ref()
            .map_or(0, |player| player.position_ms().max(0) as u64)
    }

    fn take_player_or_init(&mut self) -> Result<(), String> {
        if self.player.is_none() {
            let mut player = NativeAudioPlayer::new(self.silent).map_err(|e| format!("{e:#}"))?;
            player.set_volume(self.volume);
            self.player = Some(player);
        }
        Ok(())
    }

    fn open_and_play(&mut self, index: usize) -> Option<Track> {
        let Some(track) = self.queue.get(index).cloned() else {
            return self.fail_playback(format!("Track index {index} out of range"));
        };
        let Some(path) = track.local_path.as_deref().map(PathBuf::from) else {
            return self.fail_playback(format!("Track has no local file: {}", track.title));
        };
        match self.start_track(index, &path) {
            Ok(()) => Some(track),
            Err(err) => self.fail_playback(err),
        }
    }

    fn start_track(&mut self, index: usize, path: &Path) -> Result<(), String> {
        let fallback_duration = self.queue.get(index).map_or(0, |t| t.duration_ms);
        let next = self.upcoming_local_track(index);
        let mut queued_next = None;
        let opened_ms = {
            self.take_player_or_init()?;
            let player = self.player.as_mut().expect("player initialized");
            let opened_ms = player.open(path).map_err(|e| format!("{e:#}"))?.max(0) as u64;
            player.play().map_err(|e| format!("{e:#}"))?;
            if let Some((next_index, next_path)) = &next {
                if player.queue_next(next_path).ok().flatten().is_some() {
                    queued_next = Some(*next_index);
                }
            }
            opened_ms
        };
        self.current_index = Some(index);
        self.queued_next = queued_next;
        self.last_position_ms = 0;
        self.duration_ms = if opened_ms > 0 {
            opened_ms
        } else {
            fallback_duration
        };
        self.is_playing = true;
        self.last_error = None;
        Ok(())
    }

    fn fail_playback(&mut self, message: String) -> Option<Track> {
        if let Some(player) = self.player.as_mut() {
            player.pause();
            player.unload();
        }
        self.current_index = None;
        self.queued_next = None;
        self.duration_ms = 0;
        self.is_playing = false;
        self.last_error = Some(message);
        None
    }

    fn next_index_for(&self, index: usize) -> Option<usize> {
        let len = self.queue.len();
        if len == 0 || index >= len {
            return None;
        }
        Some(match self.play_mode {
            PlayMode::ListLoop => (index + 1) % len,
            PlayMode::SingleLoop => index,
            PlayMode::Shuffle => self.random_other_index(index),
        })
    }

    fn step_index(&self, index: usize, forward: bool) -> Option<usize> {
        let len = self.queue.len();
        if len == 0 || index >= len {
            return None;
        }
        Some(match self.play_mode {
            PlayMode::ListLoop => {
                if forward {
                    (index + 1) % len
                } else {
                    (index + len - 1) % len
                }
            }
            PlayMode::SingleLoop => index,
            PlayMode::Shuffle => self.random_other_index(index),
        })
    }

    fn random_other_index(&self, current: usize) -> usize {
        let len = self.queue.len();
        if len <= 1 {
            return 0;
        }
        let offset = rand::rng().random_range(1..len);
        (current + offset) % len
    }

    fn upcoming_local_track(&self, index: usize) -> Option<(usize, PathBuf)> {
        let next_index = self.next_index_for(index)?;
        let path = self.queue.get(next_index)?.local_path.as_deref()?;
        Some((next_index, PathBuf::from(path)))
    }

    fn arm_queued_next(&mut self) -> Option<usize> {
        let index = self.current_index?;
        let (next_index, next_path) = self.upcoming_local_track(index)?;
        let player = self.player.as_mut()?;
        player
            .queue_next(&next_path)
            .ok()
            .flatten()
            .map(|_| next_index)
    }

    /// A gapless handoff shows up as the live duration changing to the armed track's
    /// length, or as the cursor jumping back to the start of the armed track.
    fn gapless_handoff_detected(&self, position_ms: u64, live_duration_ms: u64) -> bool {
        if live_duration_ms > 0
            && self.duration_ms > 0
            && live_duration_ms.abs_diff(self.duration_ms) > 50
        {
            return true;
        }
        position_ms.saturating_add(250) < self.last_position_ms
    }

    fn adopt_gapless_handoff(&mut self, position_ms: u64, live_duration_ms: u64) -> Option<Track> {
        let index = self.queued_next.take()?;
        let track = self.queue.get(index)?.clone();
        self.current_index = Some(index);
        self.queued_next = self.arm_queued_next();
        self.duration_ms = if live_duration_ms > 0 {
            live_duration_ms
        } else {
            track.duration_ms
        };
        self.last_position_ms = position_ms;
        Some(track)
    }

    fn advance_after_end(&mut self) -> Option<Track> {
        let Some(index) = self.current_index else {
            self.is_playing = false;
            return None;
        };
        let Some(target) = self.next_index_for(index) else {
            self.is_playing = false;
            return None;
        };
        if self
            .queue
            .get(target)
            .is_some_and(|t| t.local_path.as_deref().is_none_or(|p| !Path::new(p).is_file()))
        {
            self.current_index = Some(target);
            self.queued_next = None;
            self.is_playing = false;
            self.pending_online_index = Some(target);
            return None;
        }
        self.open_and_play(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::local_music::write_test_wav;
    use crate::core::models::MusicSource;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lx_pure_rust_player_{label}_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn local_track(id: &str, wav: &Path, duration_ms: u64) -> Track {
        Track {
            id: id.to_string(),
            title: format!("Title {id}"),
            artist: "Test Artist".to_string(),
            album: String::new(),
            source: MusicSource::Local,
            duration_ms,
            local_path: Some(wav.to_string_lossy().into_owned()),
            cover_path: None,
            format_badge: Some("WAV".to_string()),
            ..Track::default()
        }
    }

    fn wait_for(timeout_ms: u64, mut cond: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(timeout_ms) {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        cond()
    }

    #[test]
    fn silent_controller_plays_seeks_pauses_and_sets_volume() {
        let dir = temp_dir("play");
        let wav = dir.join("song.wav");
        write_test_wav(&wav, 1_500);
        let track = local_track("t1", &wav, 1_500);

        let mut ctrl = PlaybackController::new(true, 0.5, PlayMode::ListLoop);
        let played = ctrl.play_queue(vec![track.clone()], 0).expect("should play");
        assert_eq!(played, track);

        let snap = ctrl.snapshot();
        assert!(snap.is_playing);
        assert_eq!(snap.current_track.as_ref().map(|t| t.id.as_str()), Some("t1"));
        assert_eq!(snap.current_index, Some(0));
        assert_eq!(snap.queue_len, 1);
        assert_eq!(ctrl.queue(), &[track.clone()]);
        assert!(snap.error.is_none());
        assert!(
            (1_400..=1_600).contains(&snap.duration_ms),
            "duration {}",
            snap.duration_ms
        );
        assert!(wait_for(800, || ctrl.snapshot().position_ms >= 50));

        ctrl.seek_ms(700);
        assert!(wait_for(800, || ctrl.snapshot().position_ms >= 650));
        assert_eq!(ctrl.snapshot().error, None);

        assert!(!ctrl.toggle_play_pause());
        assert!(!ctrl.snapshot().is_playing);
        let paused_at = ctrl.snapshot().position_ms;
        std::thread::sleep(Duration::from_millis(80));
        let still_at = ctrl.snapshot().position_ms;
        assert!(
            still_at.abs_diff(paused_at) <= 40,
            "paused position moved: {paused_at} -> {still_at}"
        );

        assert!(ctrl.toggle_play_pause());
        assert!(ctrl.snapshot().is_playing);

        ctrl.set_volume(0.25);
        ctrl.set_volume(2.0);
        assert!(ctrl.snapshot().is_playing);

        // An empty queue stops cleanly.
        assert!(ctrl.play_queue(Vec::new(), 0).is_none());
        let snap = ctrl.snapshot();
        assert_eq!(snap.current_track, None);
        assert_eq!(snap.queue_len, 0);
        assert!(!snap.is_playing);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn navigation_respects_play_modes() {
        let dir = temp_dir("nav");
        let mut tracks = Vec::new();
        for i in 0..3 {
            let wav = dir.join(format!("track{i}.wav"));
            write_test_wav(&wav, 800);
            tracks.push(local_track(&format!("t{i}"), &wav, 800));
        }

        let mut ctrl = PlaybackController::new(true, 0.8, PlayMode::ListLoop);
        assert!(ctrl.play_queue(tracks.clone(), 0).is_some());

        assert_eq!(ctrl.next().map(|t| t.id), Some("t1".to_string()));
        assert_eq!(ctrl.snapshot().current_index, Some(1));
        assert_eq!(ctrl.prev().map(|t| t.id), Some("t0".to_string()));
        assert_eq!(ctrl.prev().map(|t| t.id), Some("t2".to_string()));
        assert_eq!(ctrl.snapshot().current_index, Some(2));

        ctrl.set_play_mode(PlayMode::SingleLoop);
        assert_eq!(ctrl.next().map(|t| t.id), Some("t2".to_string()));
        assert_eq!(ctrl.snapshot().current_index, Some(2));
        assert_eq!(ctrl.prev().map(|t| t.id), Some("t2".to_string()));

        ctrl.set_play_mode(PlayMode::Shuffle);
        for _ in 0..20 {
            let before = ctrl.snapshot().current_index.expect("current index");
            ctrl.next().expect("shuffle next");
            let after = ctrl.snapshot().current_index.expect("current index");
            assert_ne!(after, before, "shuffle next must pick another track");
            ctrl.prev().expect("shuffle prev");
            let back = ctrl.snapshot().current_index.expect("current index");
            assert_ne!(back, after, "shuffle prev must pick another track");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prev_restarts_current_track_past_three_seconds() {
        let dir = temp_dir("prev_restart");
        let wav = dir.join("long.wav");
        write_test_wav(&wav, 4_500);
        let track = local_track("long", &wav, 4_500);

        let mut ctrl = PlaybackController::new(true, 0.8, PlayMode::ListLoop);
        assert!(ctrl.play_queue(vec![track.clone()], 0).is_some());
        ctrl.seek_ms(3_500);
        assert!(wait_for(800, || ctrl.snapshot().position_ms >= 3_400));

        let restarted = ctrl.prev().expect("prev should restart current track");
        assert_eq!(restarted.id, "long");
        assert_eq!(ctrl.snapshot().current_index, Some(0));
        assert!(wait_for(800, || ctrl.snapshot().position_ms < 1_500));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_advances_to_next_track_when_current_ends() {
        let dir = temp_dir("advance");
        let wav0 = dir.join("short.wav");
        let wav1 = dir.join("long.wav");
        write_test_wav(&wav0, 300);
        write_test_wav(&wav1, 900);
        let t0 = local_track("t0", &wav0, 300);
        let t1 = local_track("t1", &wav1, 900);

        let mut ctrl = PlaybackController::new(true, 0.8, PlayMode::ListLoop);
        assert!(ctrl.play_queue(vec![t0.clone(), t1.clone()], 0).is_some());
        assert_eq!(ctrl.snapshot().current_index, Some(0));

        let mut advanced = None;
        assert!(
            wait_for(2_500, || {
                let (_, changed) = ctrl.poll();
                if changed.is_some() {
                    advanced = changed;
                    true
                } else {
                    false
                }
            }),
            "playback should advance automatically after the first track ends"
        );
        assert_eq!(advanced.as_ref().map(|t| t.id.as_str()), Some("t1"));
        let snap = ctrl.snapshot();
        assert_eq!(snap.current_index, Some(1));
        assert_eq!(snap.current_track.as_ref().map(|t| t.id.as_str()), Some("t1"));
        assert!(snap.is_playing);
        assert!(
            (800..=1_000).contains(&snap.duration_ms),
            "duration {}",
            snap.duration_ms
        );
        assert!(snap.error.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
