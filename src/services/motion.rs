//! Which avatar frame plays next: the loop (the neutral clip, or the clip of the mood the host is
//! speaking in), an action's clip, and the cut between them (Python avatars/clip_scheduler.py).
//!
//! An action asked for while a clip is mid-way does not jump to the action's first frame. The clip
//! plays on for `transition::LEAD` frames while in-between frames from its last frame back to its
//! first (the neutral pose) are made, those play, then the action starts. An action asked for at a
//! clip's first frame plays at once; one asked for within `LEAD` frames of a clip's end waits for
//! the end. With no in-between frames (transitions off) an action cuts in at once, as before.
//!
//! A mood (`set_mood`) changes the loop the same way: the clip mid-way heads back to its first frame,
//! then the mood's clip loops. An action playing is not cut: the mood's loop starts when it ends.
//! Every clip starts and ends on the neutral pose, so a loop that comes round may change clips.
//!
//! An emotion may have several clips (takes of it). They play in turn: a loop takes the next one
//! each time it comes round, an action or effect each time it is asked for.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use super::transition::LEAD;

#[derive(Debug, Clone)]
pub struct MotionClip {
    pub emotion: String,
    pub start: usize,
    pub end: usize,
    /// false for a clip no mouth is drawn on (an effect that changes the face, clips.json
    /// `lip_sync`): speech waits for it to end, and it does not start while speech plays
    pub lip_sync: bool,
}

impl MotionClip {
    fn len(&self) -> usize {
        self.end - self.start
    }
}

/// The next frame: an avatar image by index, or an in-between frame of the cut from avatar frame
/// `from` to `to`, `t` of the way (0..1). `index` is the frame Ditto draws the mouth from: `from`
/// for the first half of the in-between frames, `to` after. `image` is RIFE's in-between image;
/// None when it was not made in time, and the two frames are then blended `t` of the way instead
/// of jumping from one to the other.
pub enum Shot {
    Frame(usize),
    Between { index: usize, image: Option<Arc<[u8]>>, from: usize, to: usize, t: f32 },
}

impl Shot {
    pub fn index(&self) -> usize {
        match self {
            Self::Frame(index) | Self::Between { index, .. } => *index,
        }
    }
}

/// In-between frames to make before the cut: `steps` frames strictly between images `from` and
/// `to`, set into `frames`. Not set in time, the cut jumps.
pub struct CutRequest {
    pub from: usize,
    pub to: usize,
    pub steps: usize,
    pub frames: Arc<OnceLock<Vec<Arc<[u8]>>>>,
}

pub struct MotionCursor {
    clips: Vec<MotionClip>,
    images: usize,
    steps: usize,
    /// the clip the loop plays and the offset of its next frame (with no neutral clip: no loop
    /// clip, the avatar's images in turn)
    looping: Option<usize>,
    idle: usize,
    /// the mood's clip the loop should play; None: the neutral clip
    mood: Option<usize>,
    /// the action's clip and the offset of its next frame
    action: Option<(usize, usize)>,
    cut: Option<Cut>,
    // Includes the current gift clip until its final frame.
    show: std::collections::VecDeque<usize>,
    /// how many times each emotion's takes have been picked
    turns: HashMap<String, usize>,
}

/// What plays after a cut.
#[derive(Clone, Copy)]
enum Next {
    /// an action's clip, once
    Action(usize),
    /// the loop, on this clip
    Loop(usize),
}

struct Cut {
    next: Next,
    /// frames of the current clip still played before the cut
    left: usize,
    between: Option<Between>,
}

struct Between {
    from: usize,
    to: usize,
    frames: Arc<OnceLock<Vec<Arc<[u8]>>>>,
    step: usize,
}

impl MotionCursor {
    /// `images`: the avatar's frame count, looped when it has no neutral clip.
    pub fn new(clips: Vec<MotionClip>, images: usize, steps: usize) -> Self {
        let mut cursor = Self { clips, images, steps, looping: None, idle: 0, mood: None, action: None, cut: None, show: Default::default(), turns: HashMap::new() };
        cursor.looping = cursor.loop_clip();
        cursor
    }

    pub fn in_show(&self) -> bool {
        !self.show.is_empty()
    }

    pub fn cancel_show(&mut self) {
        self.show.clear();
    }

    pub fn start_show(&mut self, keys: &[String]) -> Option<CutRequest> {
        self.show = keys.iter().filter_map(|key| self.next_take(key)).collect();
        self.start_action(*self.show.front()?)
    }

    /// Starts `action` (an emotion with a clip); returns the in-between frames to make, if any.
    pub fn act(&mut self, action: &str) -> Option<CutRequest> {
        let target = self.next_take(action)?;
        self.start_action(target)
    }

    fn start_action(&mut self, target: usize) -> Option<CutRequest> {
        if let Some(cut) = self.cut.as_mut() {
            cut.next = Next::Action(target);
            return None;
        }
        self.cut_to(Next::Action(target))
    }

    /// Whether the clips of `emotion` are lip-synced; None when the avatar has no clip of it.
    pub fn lip_sync(&self, emotion: &str) -> Option<bool> {
        self.clips.iter().find(|clip| clip.emotion == emotion).map(|clip| clip.lip_sync)
    }

    /// Whether the picture is in a clip no mouth is drawn on, or on its way into one.
    pub fn without_lips(&self) -> bool {
        let silent = |clip: usize| !self.clips[clip].lip_sync;
        if let Some(Cut { next: Next::Action(clip), .. }) = &self.cut
            && silent(*clip)
        {
            return true;
        }
        self.action.is_some_and(|(clip, at)| silent(clip) && at < self.clips[clip].len())
    }

    /// Loops the clip of `mood` (None or "neutral": the neutral clip) from now on; returns the
    /// in-between frames to make, if any. A mood the avatar has no clip for changes nothing.
    pub fn set_mood(&mut self, mood: Option<&str>) -> Option<CutRequest> {
        let target = match mood.filter(|m| *m != "neutral") {
            Some(mood) => Some(self.clips.iter().position(|clip| clip.emotion == mood)?),
            None => None,
        };
        if target == self.mood {
            return None;
        }
        self.mood = target;
        let wanted = self.loop_clip()?;
        match self.cut.as_mut() {
            // an action first: the loop it ends in is the mood's
            Some(Cut { next: Next::Action(_), .. }) => None,
            Some(cut) => {
                cut.next = Next::Loop(wanted);
                None
            }
            None if self.action.is_some() || self.looping == Some(wanted) => None,
            None => self.cut_to(Next::Loop(wanted)),
        }
    }

    /// From the clip playing, to `next`: at once at the clip's first frame, after the clip's end
    /// when that is near, otherwise through in-between frames back to the clip's first frame.
    fn cut_to(&mut self, next: Next) -> Option<CutRequest> {
        let (clip, at) = match self.action {
            Some((clip, at)) => (Some(clip), at),
            None => (self.looping, self.idle),
        };
        let Some(clip) = clip.filter(|_| self.steps > 0) else {
            self.start(next);
            return None;
        };
        let (start, n) = (self.clips[clip].start, self.clips[clip].len());
        let at = if self.action.is_some() { at } else { at % n };
        if at == 0 || at >= n {
            self.start(next); // the last frame played was the clip's end: the neutral pose
            return None;
        }
        let last = at + LEAD - 1; // the frame played just before the cut
        if last >= n - 1 {
            self.cut = Some(Cut { next, left: n - at, between: None });
            return None;
        }
        let frames = Arc::new(OnceLock::new());
        let (from, to) = (start + last, start);
        self.cut = Some(Cut { next, left: LEAD, between: Some(Between { from, to, frames: frames.clone(), step: 0 }) });
        Some(CutRequest { from, to, steps: self.steps, frames })
    }

    pub fn advance(&mut self) -> Shot {
        if let Some(cut) = self.cut.as_mut() {
            if cut.left > 0 {
                cut.left -= 1;
                return self.play_on();
            }
            if let Some(between) = cut.between.as_mut().filter(|b| b.step < self.steps) {
                let image = between.frames.get().and_then(|frames| frames.get(between.step).cloned());
                if image.is_none() && between.step == 0 {
                    tracing::warn!(
                        "in-between frames were not ready at the cut: the two frames blend instead"
                    );
                }
                let (from, to, step) = (between.from, between.to, between.step);
                let index = if step < self.steps / 2 { from } else { to };
                let t = (step + 1) as f32 / (self.steps + 1) as f32;
                between.step += 1;
                return Shot::Between {
                    index,
                    image,
                    from,
                    to,
                    t,
                };
            }
            let next = cut.next;
            self.start(next);
        }
        self.play_on()
    }

    fn start(&mut self, next: Next) {
        self.cut = None;
        match next {
            Next::Action(clip) => self.action = Some((clip, 0)),
            Next::Loop(clip) => {
                self.action = None;
                self.looping = Some(clip);
                self.idle = 0;
            }
        }
    }

    fn play_on(&mut self) -> Shot {
        if let Some((clip, next)) = self.action.as_mut() {
            let clip = &self.clips[*clip];
            if *next < clip.len() {
                *next += 1;
                return Shot::Frame(clip.start + *next - 1);
            }
            if self.cut.is_none() && self.show.pop_front().is_some() && let Some(&next) = self.show.front() {
                self.start(Next::Action(next));
                return self.play_on();
            }
            // an action ends in the neutral pose: the loop starts there, on the mood's clip
            self.action = None;
            self.looping = self.loop_clip();
            self.idle = 0;
        }
        let Some(clip) = self.looping else {
            let index = self.idle % self.images.max(1);
            self.idle = self.idle.wrapping_add(1);
            return Shot::Frame(index);
        };
        if self.idle >= self.clips[clip].len() {
            // round to the neutral pose: the loop goes on, on the mood's clip
            self.looping = self.loop_clip();
            self.idle = 0;
        }
        let clip = &self.clips[self.looping.unwrap_or(clip)];
        self.idle += 1;
        Shot::Frame(clip.start + self.idle - 1)
    }

    /// The clip the loop plays next: the next take of the mood's, else of neutral.
    fn loop_clip(&mut self) -> Option<usize> {
        let emotion = self.mood.map_or_else(|| "neutral".to_owned(), |clip| self.clips[clip].emotion.clone());
        self.next_take(&emotion)
    }

    /// The next of the clips (takes) of `emotion`, in turn; None when it has none.
    fn next_take(&mut self, emotion: &str) -> Option<usize> {
        let takes: Vec<usize> = (0..self.clips.len())
            .filter(|&i| self.clips[i].emotion == emotion && self.clips[i].len() > 0)
            .collect();
        if takes.is_empty() {
            return None;
        }
        let turn = self.turns.entry(emotion.to_owned()).or_insert(0);
        let take = takes[*turn % takes.len()];
        *turn += 1;
        Some(take)
    }
}
