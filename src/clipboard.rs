//! Copy / paste on the Advanced timeline. A copy carries the clips exactly
//! as edited — trims, length, speed, gain, framing, animations, attached
//! audio — plus selected text layers, and the media they come from, so a
//! paste reproduces them anywhere on the timeline (or in another edit).
use super::grouping::MediaGroup;
use super::*;
use crate::text::{TextId, TextItem};
use crate::track::{LinkId, MediaAsset};

#[derive(Clone, Debug)]
pub(super) struct Clipboard {
    clips: Vec<Clip>,
    texts: Vec<TextItem>,
    groups: Vec<(LinkId, MediaGroup)>,
    assets: Vec<MediaAsset>,
}

impl Clipboard {
    /// "2 clips", "1 clip and 1 text", … for status messages. Attached
    /// audio counts with its video.
    pub(super) fn describe(&self) -> String {
        let visual =
            self.clips
                .iter()
                .filter(|c| {
                    c.audio_stream.is_none()
                        || !self.clips.iter().any(|o| {
                            o.link.is_some() && o.link == c.link && o.audio_stream.is_none()
                        })
                })
                .count();
        let plural = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
        match (visual, self.texts.len()) {
            (0, t) => plural(t, "text"),
            (c, 0) => plural(c, "clip"),
            (c, t) => format!("{} and {}", plural(c, "clip"), plural(t, "text")),
        }
    }

    /// Where the copy started on its own timeline.
    pub(super) fn first_ms(&self) -> i64 {
        self.start_ms()
    }

    /// Earliest timeline position in the copy; pastes keep every item's
    /// offset from it.
    fn start_ms(&self) -> i64 {
        self.clips
            .iter()
            .map(|c| c.cut_start_ms)
            .chain(self.texts.iter().map(|t| t.start_ms))
            .min()
            .unwrap_or(0)
    }
}

/// How far to move pasted items so none of them lands on top of existing
/// content in its own lane: each collision pushes the whole paste to just
/// after the item it hit. Bounded so a pathological timeline can't loop.
fn clear_offset(p: &Project, board: &Clipboard, mut offset: i64) -> i64 {
    for _ in 0..256 {
        let clip_hit = board.clips.iter().find_map(|c| {
            let (start, end) = (c.cut_start_ms + offset, c.cut_end_ms() + offset);
            p.clips
                .iter()
                .filter(|o| {
                    o.track_id == c.track_id && start < o.cut_end_ms() && end > o.cut_start_ms
                })
                .map(|o| o.cut_end_ms() - c.cut_start_ms)
                .max()
        });
        let text_hit = board.texts.iter().find_map(|t| {
            let (start, end) = (t.start_ms + offset, t.end_ms + offset);
            p.texts
                .iter()
                .filter(|o| o.track == t.track && start < o.end_ms && end > o.start_ms)
                .map(|o| o.end_ms - t.start_ms)
                .max()
        });
        match clip_hit.into_iter().chain(text_hit).max() {
            Some(next) if next > offset => offset = next,
            _ => return offset,
        }
    }
    offset
}

impl Project {
    /// The selection (selected clips with their attached partners, or the
    /// selected text layer) as a clipboard. `None` when nothing is selected.
    pub(super) fn copy_selection(&self) -> Option<Clipboard> {
        let ids: HashSet<ClipId> = self
            .selected_clips
            .iter()
            .flat_map(|id| self.edit_ids(*id))
            .collect();
        let mut clips: Vec<Clip> = self
            .clips
            .iter()
            .filter(|c| ids.contains(&c.id))
            .cloned()
            .collect();
        clips.sort_by_key(|c| (c.cut_start_ms, c.id.0));
        let texts: Vec<TextItem> = self
            .selected_text
            .and_then(|id| self.texts.iter().find(|t| t.id == id))
            .cloned()
            .into_iter()
            .collect();
        if clips.is_empty() && texts.is_empty() {
            return None;
        }
        let groups = self
            .groups
            .iter()
            .filter(|(_, g)| g.members.iter().any(|m| ids.contains(m)))
            .map(|(link, g)| {
                (
                    *link,
                    MediaGroup {
                        members: g.members.intersection(&ids).copied().collect(),
                        attached: g.attached,
                    },
                )
            })
            .collect();
        let assets = self
            .assets
            .iter()
            .filter(|a| clips.iter().any(|c| c.asset_id == Some(a.id)))
            .cloned()
            .collect();
        Some(Clipboard {
            clips,
            texts,
            groups,
            assets,
        })
    }

    /// Paste `board` with its earliest item at `at` (moved later if that
    /// spot is taken on the items' lanes). The pasted items become the
    /// selection. Returns where the pasted content ends.
    pub(super) fn paste(&mut self, board: &Clipboard, at: i64) -> Option<i64> {
        // Media the copy came from: reuse it, or bring it in (pasting into
        // another edit). Clips whose media can't be resolved are skipped.
        let mut asset_map: HashMap<TrackId, TrackId> = HashMap::new();
        for a in &board.assets {
            let id = self.import_asset(a.source.clone());
            asset_map.insert(a.id, id);
        }
        let usable: Vec<&Clip> = board
            .clips
            .iter()
            .filter(|c| match c.asset_id {
                Some(id) => asset_map.contains_key(&id),
                None => !self.source.as_os_str().is_empty(),
            })
            .collect();
        if usable.is_empty() && board.texts.is_empty() {
            return None;
        }
        let offset = clear_offset(self, board, at.max(0) - board.start_ms());

        let mut link_map: HashMap<LinkId, LinkId> = HashMap::new();
        let mut clip_map: HashMap<ClipId, ClipId> = HashMap::new();
        let mut lane_map: HashMap<TrackId, TrackId> = HashMap::new();
        let mut end = at;
        let mut pasted = HashSet::new();
        for c in usable {
            let mut copy = *c;
            copy.id = self.id_gen.next_clip();
            copy.cut_start_ms += offset;
            copy.link = c
                .link
                .map(|l| *link_map.entry(l).or_insert_with(|| self.id_gen.next_link()));
            copy.asset_id = c.asset_id.and_then(|id| asset_map.get(&id).copied());
            let kind = self
                .tracks
                .iter()
                .find(|t| t.id == c.track_id)
                .map(|t| t.kind)
                .unwrap_or(if c.audio_stream.is_some() {
                    TrackKind::Audio
                } else {
                    TrackKind::Video
                });
            // Same lane when free; else the lane a sibling already moved
            // to; else any free lane of the kind; else a new lane next to it.
            let (start, stop) = (copy.cut_start_ms, copy.cut_end_ms());
            copy.track_id = self
                .available_lane(kind, Some(c.track_id), start, stop)
                .or_else(|| {
                    lane_map
                        .get(&c.track_id)
                        .and_then(|l| self.available_lane(kind, Some(*l), start, stop))
                })
                .or_else(|| {
                    self.tracks
                        .iter()
                        .filter(|t| t.kind == kind)
                        .find_map(|t| self.available_lane(kind, Some(t.id), start, stop))
                })
                .unwrap_or_else(|| {
                    let index = self
                        .tracks
                        .iter()
                        .position(|t| t.id == c.track_id)
                        .map(|i| i + 1)
                        .unwrap_or(self.tracks.len());
                    self.new_track(kind, index)
                });
            lane_map.insert(c.track_id, copy.track_id);
            end = end.max(stop);
            clip_map.insert(c.id, copy.id);
            pasted.insert(copy.id);
            self.clips.push(copy);
        }
        for (link, g) in &board.groups {
            let members: HashSet<ClipId> = g
                .members
                .iter()
                .filter_map(|m| clip_map.get(m).copied())
                .collect();
            if members.is_empty() {
                continue;
            }
            let key = link_map
                .get(link)
                .copied()
                .unwrap_or_else(|| self.id_gen.next_link());
            self.groups.insert(
                key,
                MediaGroup {
                    members,
                    attached: g.attached,
                },
            );
        }
        let mut last_text: Option<TextId> = None;
        for t in &board.texts {
            let mut copy = t.clone();
            copy.id = self.id_gen.next_text();
            copy.start_ms += offset;
            copy.end_ms += offset;
            let lane_ok = |p: &Project, lane: TrackId| {
                p.tracks
                    .iter()
                    .any(|tr| tr.id == lane && tr.kind == TrackKind::Text)
                    && p.text_lane_free(lane, copy.start_ms, copy.end_ms, None)
            };
            if !lane_ok(self, copy.track) {
                let index = self
                    .tracks
                    .iter()
                    .position(|tr| tr.id == t.track)
                    .unwrap_or(0);
                copy.track = self.new_track(TrackKind::Text, index);
            }
            end = end.max(copy.end_ms);
            last_text = Some(copy.id);
            self.texts.push(copy);
        }
        self.selected_clips = pasted;
        self.selected_text = if self.selected_clips.is_empty() {
            last_text
        } else {
            None
        };
        Some(end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::MediaInfo;
    use crate::track::LayerSource;

    fn project_with(media: MediaInfo) -> (Project, TrackId) {
        let mut p = Project::empty();
        p.mode = EditMode::MultiTrack;
        let asset = p.import_asset(LayerSource {
            path: "/tmp/halo-clipboard-a.mp4".into(),
            media,
        });
        (p, asset)
    }

    fn video(audio: usize) -> MediaInfo {
        MediaInfo {
            duration_ms: 20_000,
            width: 1920,
            height: 1080,
            fps: 60.0,
            video_codec: "h264".into(),
            audio_codec: Some("aac".into()),
            audio_stream_count: audio,
            still: false,
        }
    }

    #[test]
    fn paste_keeps_every_edit_and_lands_after_the_original() {
        let (mut p, asset) = project_with(video(1));
        let id = p.place_asset(asset, 1_000, None, 0).unwrap();
        // Edit it: trim, speed, framing, animation.
        for c in p.clips.iter_mut() {
            c.src_start_ms = 2_000;
            c.src_end_ms = 6_000;
            c.speed = 2.0;
            c.transform.scale = 0.5;
            c.transform.x = 0.25;
            c.animation.intro = crate::animation::Effect::SnapZoom;
        }
        p.selected_clips = [id].into_iter().collect();
        let board = p.copy_selection().unwrap();
        assert_eq!(board.clips.len(), 2, "attached audio comes along");
        // Pasting at the original's start must not stack on it.
        let end = p.paste(&board, 1_000).unwrap();
        assert_eq!(p.clips.len(), 4);
        let originals: Vec<_> = p.clips[..2].to_vec();
        let copies: Vec<_> = p.clips[2..].to_vec();
        for (o, c) in originals.iter().zip(&copies) {
            assert_eq!(c.cut_start_ms, o.cut_end_ms(), "placed right after");
            assert_eq!(c.track_id, o.track_id, "same lane");
            assert_eq!(
                (c.src_start_ms, c.src_end_ms),
                (o.src_start_ms, o.src_end_ms)
            );
            assert_eq!(c.speed, o.speed);
            assert_eq!(c.transform.scale, o.transform.scale);
            assert_eq!(c.transform.x, o.transform.x);
            assert_eq!(c.animation.intro, o.animation.intro);
            assert_ne!(c.id, o.id);
        }
        assert_eq!(
            copies[0].link, copies[1].link,
            "copy stays attached to its audio"
        );
        assert_ne!(copies[0].link, originals[0].link, "but not to the original");
        assert_eq!(end, copies[0].cut_end_ms());
        assert!(p
            .selected_clips
            .iter()
            .all(|id| copies.iter().any(|c| c.id == *id)));
        // Pasting again keeps going down the same lane.
        let again = p.paste(&board, 1_000).unwrap();
        assert_eq!(again, end + copies[0].duration_ms());
        assert_eq!(p.tracks.len(), 2, "no extra lanes for back-to-back pastes");
    }

    #[test]
    fn stretched_picture_pastes_at_the_playhead_with_its_length() {
        let (mut p, asset) = project_with(MediaInfo {
            duration_ms: crate::media::STILL_SOURCE_MS,
            width: 800,
            height: 600,
            fps: 30.0,
            video_codec: "png".into(),
            audio_codec: None,
            audio_stream_count: 0,
            still: true,
        });
        let id = p.place_asset(asset, 0, None, 0).unwrap();
        p.clips[0].src_end_ms = 12_345; // stretched from the 5 s default
        p.clips[0].transform.opacity = 0.4;
        p.selected_clips = [id].into_iter().collect();
        let board = p.copy_selection().unwrap();
        let end = p.paste(&board, 30_000).unwrap();
        let copy = p.clips.last().unwrap();
        assert_eq!(copy.cut_start_ms, 30_000);
        assert_eq!(copy.duration_ms(), 12_345);
        assert_eq!(copy.transform.opacity, 0.4);
        assert_eq!(copy.track_id, p.clips[0].track_id);
        assert_eq!(end, 42_345);
    }

    #[test]
    fn text_layers_copy_and_paste_with_their_styling() {
        let (mut p, _) = project_with(video(0));
        let lane = p.new_track(TrackKind::Text, 0);
        let id = p.id_gen.next_text();
        let mut item = TextItem::new(id, lane, 0, 3_000);
        item.text = "GG".into();
        item.x = 0.2;
        p.texts.push(item);
        p.selected_text = Some(id);
        let board = p.copy_selection().unwrap();
        p.paste(&board, 0).unwrap();
        let copy = p.texts.last().unwrap();
        assert_eq!(copy.text, "GG");
        assert_eq!(copy.x, 0.2);
        assert_eq!((copy.start_ms, copy.end_ms), (3_000, 6_000));
        assert_eq!(copy.track, lane);
        assert_eq!(p.selected_text, Some(copy.id));
    }

    #[test]
    fn paste_into_another_edit_brings_the_media_along() {
        let (mut p, asset) = project_with(video(0));
        let id = p.place_asset(asset, 0, None, 0).unwrap();
        p.selected_clips = [id].into_iter().collect();
        let board = p.copy_selection().unwrap();
        let mut other = Project::empty();
        other.mode = EditMode::MultiTrack;
        other.paste(&board, 0).unwrap();
        assert_eq!(other.assets.len(), 1);
        assert_eq!(other.clips[0].asset_id, Some(other.assets[0].id));
        assert_eq!(other.tracks.len(), 1);
    }

    #[test]
    fn nothing_selected_copies_nothing() {
        let (p, _) = project_with(video(1));
        assert!(p.copy_selection().is_none());
    }
}
