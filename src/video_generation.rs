//! Port of upstream `plugins/video_gen/fal/references.py`,
//! `plugins/video_gen/fal/media_ops.py`, `tools/fal_media_inputs.py` and the
//! v1.0.5 `video_generate` input contract (`agent/video_gen_provider.py`,
//! `tools/video_generation_tool.py`).

use std::collections::BTreeMap;
use std::path::Path;

use base64::Engine as _;
use serde_json::{json, Map, Value};

pub const KINDS: [&str; 3] = ["image", "video", "audio"];
pub fn tool_key(kind: &str) -> &'static str {
    match kind {
        "image" => "reference_image_urls",
        "video" => "reference_video_urls",
        _ => "reference_audio_urls",
    }
}
pub fn capability_key(kind: &str) -> &'static str {
    match kind {
        "image" => "max_reference_images",
        "video" => "max_reference_videos",
        _ => "max_reference_audios",
    }
}

pub const ROLLOUT_HAPPY_WAN_REFERENCE_AUDIO: &str = "happy_wan_reference_audio";
pub const ROLLOUT_KLING_45_END_FRAME: &str = "kling_45_end_frame";
pub const ROLLOUT_GROK_15_REFERENCE_BILLING: &str = "grok_15_reference_billing";

#[derive(Clone, Debug)]
pub struct RolloutState {
    flags: BTreeMap<String, bool>,
}
impl Default for RolloutState {
    fn default() -> Self {
        Self::shipped()
    }
}
impl RolloutState {
    pub fn shipped() -> Self {
        let mut flags = BTreeMap::new();
        flags.insert(ROLLOUT_HAPPY_WAN_REFERENCE_AUDIO.to_owned(), true);
        flags.insert(ROLLOUT_KLING_45_END_FRAME.to_owned(), true);
        flags.insert(ROLLOUT_GROK_15_REFERENCE_BILLING.to_owned(), false);
        Self { flags }
    }
    pub fn set(&mut self, key: &str, enabled: bool) {
        self.flags.insert(key.to_owned(), enabled);
    }
    pub fn enabled(&self, key: Option<&str>) -> bool {
        match key {
            None => true,
            Some(k) => *self.flags.get(k).unwrap_or(&false),
        }
    }
}

pub fn rollout_reason(key: &str) -> String {
    let reason = match key {
        ROLLOUT_HAPPY_WAN_REFERENCE_AUDIO => {
            "reference audio is not available on the Nous managed route yet (it waits on a gateway update)"
        }
        ROLLOUT_KLING_45_END_FRAME => {
            "an end frame is not available on the Nous managed route yet (it waits on a gateway update)"
        }
        ROLLOUT_GROK_15_REFERENCE_BILLING => {
            "reference-to-video is not enabled for billing on the Nous managed route yet"
        }
        _ => "this input is not available on the Nous managed route yet",
    };
    format!("{reason}. Leave it out, or set FAL_KEY and select FAL in `hermes tools` to run it on direct FAL")
}

#[derive(Clone, Debug)]
pub struct RefSpec {
    pub endpoint: &'static str,
    pub keys: &'static [(&'static str, &'static str)],
    pub direct: &'static [(&'static str, usize)],
    pub managed: &'static [(&'static str, usize)],
    pub min_images: usize,
    pub min_videos: usize,
    pub max_total: Option<usize>,
    pub audio_needs_visual: bool,
    pub managed_rollout: &'static [(&'static str, &'static str)],
    pub overrides_resolutions: Option<&'static [&'static str]>,
    pub overrides_durations: Option<(u32, u32)>,
    pub overrides_duration_enum: Option<&'static [u32]>,
}

const WAN_KEYS: &[(&str, &str)] = &[
    ("image", "reference_image_urls"),
    ("video", "reference_video_urls"),
    ("audio", "reference_audio_urls"),
];
const IMAGE_URLS: &[(&str, &str)] = &[("image", "image_urls")];
const REFERENCE_IMAGE_URLS: &[(&str, &str)] = &[("image", "reference_image_urls")];
const SEEDANCE_KEYS: &[(&str, &str)] = &[
    ("image", "image_urls"),
    ("video", "video_urls"),
    ("audio", "audio_urls"),
];
const H3_MAX_DIRECT: &[(&str, usize)] = &[("image", 9), ("video", 3), ("audio", 3)];
const SEEDANCE_DIRECT: &[(&str, usize)] = &[("image", 9), ("video", 3), ("audio", 3)];
const HAPPY_WAN_DIRECT: &[(&str, usize)] = &[("image", 50), ("video", 10), ("audio", 10)];
const HAPPY_WAN_MANAGED: &[(&str, usize)] = &[("image", 50), ("audio", 10)];
const HAPPY_WAN_ROLLOUT: &[(&str, &str)] = &[("audio", ROLLOUT_HAPPY_WAN_REFERENCE_AUDIO)];

const GROK_RES: &[&str] = &["480p", "720p"];
const WAN26_DUR: &[u32] = &[5, 10];

fn spec(family_id: &str) -> Option<RefSpec> {
    let s = match family_id {
        "kling-o3" => RefSpec {
            endpoint: "fal-ai/kling-video/o3/standard/reference-to-video",
            keys: IMAGE_URLS,
            direct: &[("image", 7)],
            managed: &[("image", 7)],
            min_images: 0,
            min_videos: 0,
            max_total: None,
            audio_needs_visual: false,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "wan-3.0" => RefSpec {
            endpoint: "alibaba/wan-3.0/reference-to-video",
            keys: WAN_KEYS,
            direct: &[("image", 10), ("video", 5), ("audio", 5)],
            managed: &[("image", 10)],
            min_images: 0,
            min_videos: 0,
            max_total: None,
            audio_needs_visual: false,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "wan-3.0-prime" => RefSpec {
            endpoint: "alibaba/wan-3.0-prime/reference-to-video",
            keys: WAN_KEYS,
            direct: &[("image", 10), ("video", 5), ("audio", 5)],
            managed: &[("image", 10)],
            min_images: 0,
            min_videos: 0,
            max_total: None,
            audio_needs_visual: false,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "wan-2.6" => RefSpec {
            endpoint: "wan/v2.6/reference-to-video",
            keys: &[("video", "video_urls")],
            direct: &[("video", 3)],
            managed: &[],
            min_images: 0,
            min_videos: 1,
            max_total: None,
            audio_needs_visual: false,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: Some((5, 10)),
            overrides_duration_enum: Some(WAN26_DUR),
        },
        "happy-wan" => RefSpec {
            endpoint: "alibaba/happy-wan/reference-to-video",
            keys: WAN_KEYS,
            direct: HAPPY_WAN_DIRECT,
            managed: HAPPY_WAN_MANAGED,
            min_images: 0,
            min_videos: 0,
            max_total: None,
            audio_needs_visual: false,
            managed_rollout: HAPPY_WAN_ROLLOUT,
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "happy-wan-prime" => RefSpec {
            endpoint: "alibaba/happy-wan/prime/reference-to-video",
            keys: WAN_KEYS,
            direct: HAPPY_WAN_DIRECT,
            managed: HAPPY_WAN_MANAGED,
            min_images: 0,
            min_videos: 0,
            max_total: None,
            audio_needs_visual: false,
            managed_rollout: HAPPY_WAN_ROLLOUT,
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "minimax-h3" => RefSpec {
            endpoint: "minimax/h3/reference-to-video",
            keys: WAN_KEYS,
            direct: &[("image", 9), ("video", 3), ("audio", 3)],
            managed: &[("image", 9)],
            min_images: 0,
            min_videos: 0,
            max_total: Some(12),
            audio_needs_visual: false,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "minimax-h3-max" => RefSpec {
            endpoint: "minimax/h3-max/reference-to-video",
            keys: WAN_KEYS,
            direct: H3_MAX_DIRECT,
            managed: &[],
            min_images: 0,
            min_videos: 0,
            max_total: Some(12),
            audio_needs_visual: false,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "minimax-h3-max-turbo" => RefSpec {
            endpoint: "minimax/h3-max-turbo/reference-to-video",
            keys: WAN_KEYS,
            direct: H3_MAX_DIRECT,
            managed: &[],
            min_images: 0,
            min_videos: 0,
            max_total: Some(12),
            audio_needs_visual: false,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "grok-imagine-1.5" => RefSpec {
            endpoint: "xai/grok-imagine-video/v1.5/reference-to-video",
            keys: REFERENCE_IMAGE_URLS,
            direct: &[("image", 7)],
            managed: &[("image", 7)],
            min_images: 1,
            min_videos: 0,
            max_total: None,
            audio_needs_visual: false,
            managed_rollout: &[("*", ROLLOUT_GROK_15_REFERENCE_BILLING)],
            overrides_resolutions: Some(GROK_RES),
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "grok-imagine" => RefSpec {
            endpoint: "xai/grok-imagine-video/reference-to-video",
            keys: REFERENCE_IMAGE_URLS,
            direct: &[("image", 7)],
            managed: &[("image", 7)],
            min_images: 1,
            min_videos: 0,
            max_total: None,
            audio_needs_visual: false,
            managed_rollout: &[],
            overrides_resolutions: Some(GROK_RES),
            overrides_durations: Some((1, 10)),
            overrides_duration_enum: None,
        },
        "gemini-omni-flash" => RefSpec {
            endpoint: "google/gemini-omni-flash/v1.1/reference-to-video",
            keys: &[("image", "image_urls"), ("video", "reference_video_urls")],
            direct: &[("image", 10), ("video", 3)],
            managed: &[("image", 10)],
            min_images: 0,
            min_videos: 0,
            max_total: None,
            audio_needs_visual: false,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "happy-horse" => RefSpec {
            endpoint: "alibaba/happy-horse/v1.1/reference-to-video",
            keys: IMAGE_URLS,
            direct: &[("image", 9)],
            managed: &[("image", 9)],
            min_images: 1,
            min_videos: 0,
            max_total: None,
            audio_needs_visual: false,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "seedance-2.0" => RefSpec {
            endpoint: "bytedance/seedance-2.0/reference-to-video",
            keys: SEEDANCE_KEYS,
            direct: SEEDANCE_DIRECT,
            managed: &[],
            min_images: 0,
            min_videos: 0,
            max_total: Some(12),
            audio_needs_visual: true,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "seedance-2.0-mini" => RefSpec {
            endpoint: "bytedance/seedance-2.0/mini/reference-to-video",
            keys: SEEDANCE_KEYS,
            direct: SEEDANCE_DIRECT,
            managed: &[],
            min_images: 0,
            min_videos: 0,
            max_total: Some(12),
            audio_needs_visual: true,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "seedance-2.0-fast" => RefSpec {
            endpoint: "bytedance/seedance-2.0/fast/reference-to-video",
            keys: SEEDANCE_KEYS,
            direct: SEEDANCE_DIRECT,
            managed: &[],
            min_images: 0,
            min_videos: 0,
            max_total: Some(12),
            audio_needs_visual: true,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        "seedance-2.5" => RefSpec {
            endpoint: "bytedance/seedance-2.5/reference-to-video",
            keys: SEEDANCE_KEYS,
            direct: &[("image", 30), ("video", 10), ("audio", 10)],
            managed: &[],
            min_images: 0,
            min_videos: 0,
            max_total: Some(50),
            audio_needs_visual: false,
            managed_rollout: &[],
            overrides_resolutions: None,
            overrides_durations: None,
            overrides_duration_enum: None,
        },
        _ => return None,
    };
    Some(s)
}

pub fn reference_endpoint(family_id: &str) -> Option<&'static str> {
    spec(family_id).map(|s| s.endpoint)
}

fn limit_of<'a>(table: &'a [(&'a str, usize)], kind: &str) -> Option<usize> {
    table.iter().find(|(k, _)| *k == kind).map(|(_, n)| *n)
}

fn rollout_key(s: &RefSpec, kind: &str) -> Option<&'static str> {
    s.managed_rollout
        .iter()
        .find(|(k, _)| *k == kind)
        .or_else(|| s.managed_rollout.iter().find(|(k, _)| *k == "*"))
        .map(|(_, key)| *key)
}

fn limit_with(s: &RefSpec, kind: &str, managed: bool, rollout: &RolloutState) -> Option<usize> {
    if !managed {
        return limit_of(s.direct, kind);
    }
    if !rollout.enabled(rollout_key(s, kind)) {
        return None;
    }
    limit_of(s.managed, kind)
}

pub fn limits(family_id: &str, managed: bool, rollout: &RolloutState) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    if let Some(s) = spec(family_id) {
        for (kind, _) in s.direct {
            if let Some(n) = limit_with(&s, kind, managed, rollout) {
                out.insert((*kind).to_owned(), n);
            }
        }
        for (kind, _) in s.managed {
            if let Some(n) = limit_with(&s, kind, managed, rollout) {
                out.insert((*kind).to_owned(), n);
            }
        }
    }
    out
}

pub fn pending_reason(
    family_id: &str,
    kind: &str,
    managed: bool,
    rollout: &RolloutState,
) -> Option<String> {
    let s = spec(family_id)?;
    if !managed || limit_of(s.managed, kind).is_none() {
        return None;
    }
    let key = rollout_key(&s, kind)?;
    if rollout.enabled(Some(key)) {
        None
    } else {
        Some(rollout_reason(key))
    }
}

pub fn capability_fields(
    family_id: &str,
    managed: bool,
    rollout: &RolloutState,
) -> Map<String, Value> {
    let caps = limits(family_id, managed, rollout);
    let mut out = Map::new();
    for kind in KINDS {
        out.insert(
            capability_key(kind).to_owned(),
            json!(caps.get(kind).copied().unwrap_or(0)),
        );
    }
    if managed && caps.get("audio").copied().unwrap_or(0) > 0 {
        out.insert("reference_audio_requires_pcm_wav".to_owned(), json!(true));
    }
    let spec = spec(family_id);
    out.insert(
        "min_reference_images".to_owned(),
        json!(if caps.contains_key("image") {
            spec.as_ref().map(|s| s.min_images).unwrap_or(0)
        } else {
            0
        }),
    );
    out.insert(
        "min_reference_videos".to_owned(),
        json!(if caps.contains_key("video") {
            spec.as_ref().map(|s| s.min_videos).unwrap_or(0)
        } else {
            0
        }),
    );
    let mut reasons = Map::new();
    for kind in KINDS {
        if let Some(reason) = pending_reason(family_id, kind, managed, rollout) {
            reasons.insert(tool_key(kind).to_owned(), json!(reason));
        }
    }
    if !reasons.is_empty() {
        out.insert("unsupported_reasons".to_owned(), Value::Object(reasons));
    }
    out
}

pub fn families_taking(
    kind: &str,
    managed: bool,
    rollout: &RolloutState,
    catalog: Option<&[&str]>,
) -> Vec<String> {
    const ALL: [&str; 18] = [
        "kling-o3",
        "wan-3.0",
        "wan-3.0-prime",
        "wan-2.6",
        "happy-wan",
        "happy-wan-prime",
        "minimax-h3",
        "minimax-h3-max",
        "minimax-h3-max-turbo",
        "grok-imagine-1.5",
        "grok-imagine",
        "gemini-omni-flash",
        "happy-horse",
        "seedance-2.0",
        "seedance-2.0-mini",
        "seedance-2.0-fast",
        "seedance-2.5",
        "kling-o3",
    ];
    let mut out = Vec::new();
    for fid in ALL {
        if out.iter().any(|x: &String| x == fid) {
            continue;
        }
        if catalog.map(|c| !c.contains(&fid)).unwrap_or(false) {
            continue;
        }
        if limits(fid, managed, rollout)
            .get(kind)
            .copied()
            .unwrap_or(0)
            > 0
        {
            out.push(fid.to_owned());
        }
    }
    out
}

pub fn reference_family_overrides(family_id: &str) -> Option<Map<String, Value>> {
    let s = spec(family_id)?;
    let mut out = Map::new();
    if let Some(res) = s.overrides_resolutions {
        out.insert("resolutions".to_owned(), json!(res));
    }
    if let Some((min, max)) = s.overrides_durations {
        out.insert("durations".to_owned(), json!([min, max]));
    }
    if let Some(enum_vals) = s.overrides_duration_enum {
        out.insert("duration_enum".to_owned(), json!(enum_vals));
    }
    out.insert("image_drop_keys".to_owned(), json!([]));
    Some(out)
}

pub fn refusal(
    family_id: &str,
    refs: &BTreeMap<String, Vec<String>>,
    managed: bool,
    rollout: &RolloutState,
    image_url: Option<&str>,
    end_image_url: Option<&str>,
    camera_motion: Option<&str>,
    duration: Option<i64>,
    catalog: Option<&[&str]>,
) -> Option<(String, String)> {
    if refs.is_empty() {
        return None;
    }
    let route = if managed {
        "the Nous managed FAL route"
    } else {
        "direct FAL (FAL_KEY)"
    };
    let caps = limits(family_id, managed, rollout);
    for kind in KINDS {
        let items = refs.get(kind).map(|v| v.as_slice()).unwrap_or(&[]);
        if items.is_empty() {
            continue;
        }
        let allowed = caps.get(kind).copied().unwrap_or(0);
        if allowed == 0 {
            if let Some(reason) = pending_reason(family_id, kind, managed, rollout) {
                return Some((
                    format!("FAL family {family_id}: {} — {reason}.", tool_key(kind)),
                    "reference_pending_rollout".to_owned(),
                ));
            }
            let takes = families_taking(kind, managed, rollout, catalog);
            let takes = if takes.is_empty() {
                "none".to_owned()
            } else {
                takes.join(", ")
            };
            return Some((
                format!(
                    "FAL family {family_id} does not take {} on {route}. Leave it out, or pick a family that does in `hermes tools` → Video Generation: {takes}.",
                    tool_key(kind)
                ),
                "reference_unsupported".to_owned(),
            ));
        }
        if items.len() > allowed {
            return Some((
                format!(
                    "{} takes at most {allowed} items for {family_id} on {route}; got {}. Pass {allowed} or fewer.",
                    tool_key(kind),
                    items.len()
                ),
                "too_many_references".to_owned(),
            ));
        }
    }
    let spec = spec(family_id).expect("limits() implies a spec");
    let total: usize = refs.values().map(|v| v.len()).sum();
    if let Some(max_total) = spec.max_total {
        if total > max_total {
            return Some((
                format!(
                    "{family_id} takes at most {max_total} reference files in all (images + videos + audio); got {total}. Drop some references."
                ),
                "too_many_references".to_owned(),
            ));
        }
    }
    for (kind, minimum) in [("image", spec.min_images), ("video", spec.min_videos)] {
        let n = refs.get(kind).map(|v| v.len()).unwrap_or(0);
        if n < minimum {
            return Some((
                format!(
                    "{family_id}'s reference-to-video needs at least {minimum} item(s) in {}; add them.",
                    tool_key(kind)
                ),
                format!("missing_reference_{kind}s"),
            ));
        }
    }
    if spec.audio_needs_visual
        && refs.get("audio").map(|v| !v.is_empty()).unwrap_or(false)
        && !(refs.get("image").map(|v| !v.is_empty()).unwrap_or(false)
            || refs.get("video").map(|v| !v.is_empty()).unwrap_or(false))
    {
        return Some((
            format!("{family_id} needs at least one reference image or video alongside reference audio; add one."),
            "audio_reference_without_visual".to_owned(),
        ));
    }
    if managed && refs.get("audio").map(|v| !v.is_empty()).unwrap_or(false) {
        if duration.is_none() {
            return Some((
                "reference_audio_urls on the Nous managed route needs an explicit duration: pass duration (seconds, 2-45).".to_owned(),
                "reference_needs_duration".to_owned(),
            ));
        }
        let remote = refs["audio"].iter().any(|item| {
            let low = item.trim_start().to_ascii_lowercase();
            low.starts_with("http://") || low.starts_with("https://")
        });
        if remote {
            return Some((
                "reference_audio_urls on the Nous managed route must be local PCM WAV files (or data: URLs): the gateway takes only audio uploaded through it. Download the clip and pass the local path.".to_owned(),
                "reference_not_owned".to_owned(),
            ));
        }
    }
    let mut combined = Vec::new();
    for (name, value) in [
        ("image_url", image_url),
        ("end_image_url", end_image_url),
        ("camera_motion", camera_motion),
    ] {
        if value.map(|v| !v.is_empty()).unwrap_or(false) {
            combined.push(name);
        }
    }
    if !combined.is_empty() {
        return Some((
            format!(
                "{} cannot be combined with reference inputs: reference-to-video takes only the prompt and the reference lists. Put the starting image in reference_image_urls instead.",
                combined.join(", ")
            ),
            "conflicting_inputs".to_owned(),
        ));
    }
    None
}

pub fn payload_field_names(
    family_id: &str,
    managed: bool,
) -> Option<&'static [(&'static str, &'static str)]> {
    if managed {
        Some(WAN_KEYS)
    } else {
        spec(family_id).map(|s| s.keys)
    }
}

pub fn payload_fields(
    family_id: &str,
    refs: &BTreeMap<String, Vec<String>>,
    managed: bool,
) -> BTreeMap<String, Vec<String>> {
    let keys = payload_field_names(family_id, managed).unwrap_or(WAN_KEYS);
    let mut out = BTreeMap::new();
    for (kind, items) in refs {
        if let Some((_, key)) = keys.iter().find(|(k, _)| k == kind) {
            out.insert((*key).to_owned(), items.clone());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// PCM WAV contract (managed gateway, hermes-portal#2746)
// ---------------------------------------------------------------------------

const WAV_RATES: [u32; 6] = [16000, 22050, 24000, 32000, 44100, 48000];
const WAV_MAX_BYTES: usize = 15 * 1024 * 1024;
const WAV_CLIP_SECONDS: (f64, f64) = (2.0, 45.0);
const WAV_TOTAL_SECONDS: f64 = 45.0;
const WAV_FIX: &str =
    "convert it with: ffmpeg -i in.mp3 -ac 2 -ar 44100 -c:a pcm_s16le -map_metadata -1 out.wav";

fn le_u16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
fn le_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

pub fn pcm_wav_seconds(data: &[u8]) -> Result<f64, String> {
    if data.len() > WAV_MAX_BYTES {
        return Err(format!(
            "is {} bytes, over the 15 MB per-file limit; trim or downmix it",
            data.len()
        ));
    }
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(format!("is not a WAV file; {WAV_FIX}"));
    }
    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32, u32, u16, u16)> = None;
    while pos + 8 <= data.len() {
        let chunk_id = &data[pos..pos + 4];
        let size = le_u32(&data[pos + 4..pos + 8]) as usize;
        let body_start = pos + 8;
        let padded = size + (size & 1);
        let body_end = body_start.checked_add(size);
        let full_end = body_start.checked_add(padded);
        if chunk_id == b"fmt " {
            if fmt.is_some() || size < 16 || body_end.map(|e| e > data.len()).unwrap_or(true) {
                return Err(format!(
                    "has a duplicate or malformed WAV fmt chunk; {WAV_FIX}"
                ));
            }
            let b = &data[body_start..body_start + 16];
            fmt = Some((
                le_u16(&b[0..2]),
                le_u16(&b[2..4]),
                le_u32(&b[4..8]),
                le_u32(&b[8..12]),
                le_u16(&b[12..14]),
                le_u16(&b[14..16]),
            ));
        } else if chunk_id == b"data" {
            let (tag, channels, rate, byte_rate, block_align, bits) = match fmt {
                Some(f) if body_end.map(|e| e <= data.len()).unwrap_or(false) => f,
                _ => {
                    return Err(format!(
                        "has an incomplete WAV header or data chunk; {WAV_FIX}"
                    ))
                }
            };
            if tag != 1
                || bits != 16
                || !(channels == 1 || channels == 2)
                || !WAV_RATES.contains(&rate)
                || block_align != channels * 2
                || byte_rate != rate * block_align as u32
            {
                return Err(format!(
                    "must be 16-bit PCM WAV, mono or stereo, at 16/22.05/24/32/44.1/48 kHz (got format {tag}, {bits}-bit, {channels} ch, {rate} Hz); {WAV_FIX}"
                ));
            }
            let frames = (size as f64) / (block_align as f64);
            return Ok(frames / rate as f64);
        }
        match full_end {
            Some(e) if e <= data.len() => pos = e,
            _ => break,
        }
    }
    Err(format!(
        "is not a complete PCM WAV file (no fmt/data chunks); {WAV_FIX}"
    ))
}

pub fn check_managed_audio(staged: &[(usize, &str, &str, Vec<u8>)]) -> Result<(), String> {
    let mut total = 0.0f64;
    let mut index = 0usize;
    for (_, kind, _, data) in staged {
        if *kind != "audio" {
            continue;
        }
        let seconds =
            pcm_wav_seconds(data).map_err(|e| format!("reference_audio_urls[{index}] {e}"))?;
        if seconds < WAV_CLIP_SECONDS.0 || seconds > WAV_CLIP_SECONDS.1 {
            return Err(format!(
                "reference_audio_urls[{index}] is {seconds:.1} s; each clip must be 2-45 s. Trim or replace it."
            ));
        }
        total += seconds;
        index += 1;
    }
    if total > WAV_TOTAL_SECONDS {
        return Err(format!(
            "reference_audio_urls add up to {total:.1} s; all clips together must be at most 45 s. Trim or drop some."
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Media input staging / delivery (`tools/fal_media_inputs.py`)
// ---------------------------------------------------------------------------

pub const MAX_MEDIA_BYTES: usize = 200 * 1024 * 1024;
pub const INLINE_IMAGE_MAX_BYTES: usize = 3_500_000;
pub const FREE_CREDITS_EXHAUSTED: &str = "FREE_CREDITS_EXHAUSTED";

#[derive(Clone, Debug)]
pub struct StagedItem {
    pub index: usize,
    pub kind: String,
    /// Present for remote inputs that pass through untouched.
    pub remote: Option<String>,
    pub mime: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct UploadRefusal {
    pub code: String,
    pub message: String,
}

pub trait MediaUploader {
    fn upload(&mut self, data: &[u8], mime: &str, kind: &str) -> Result<String, UploadRefusal>;
}

fn sniff_image(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn sniff_video(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        let brand = &data[8..12];
        return if brand == b"qt  " {
            Some("video/quicktime")
        } else {
            Some("video/mp4")
        };
    }
    if data.len() >= 4 && data[0..4] == [0x1a, 0x45, 0xdf, 0xa3] {
        // EBML: webm carries a "webm" DocType, matroska carries "matroska".
        let head = &data[..data.len().min(4096)];
        return if head.windows(4).any(|w| w == b"webm") {
            Some("video/webm")
        } else {
            Some("video/x-matroska")
        };
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"AVI " {
        return Some("video/x-msvideo");
    }
    None
}

fn sniff_audio(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if data.starts_with(b"ID3") {
        return Some("audio/mpeg");
    }
    if data.len() >= 2 && data[0] == 0xff && (data[1] & 0xe0) == 0xe0 {
        return Some("audio/mpeg");
    }
    if data.starts_with(b"OggS") {
        return Some("audio/ogg");
    }
    if data.starts_with(b"fLaC") {
        return Some("audio/flac");
    }
    None
}

fn sniff_for(kind: &str, data: &[u8]) -> Option<&'static str> {
    match kind {
        "image" => sniff_image(data),
        "video" => sniff_video(data),
        "audio" => sniff_audio(data),
        _ => None,
    }
}

pub fn valid_remote_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .or_else(|| trimmed.strip_prefix("HTTPS://"))
        .or_else(|| trimmed.strip_prefix("HTTP://"))
        .or_else(|| trimmed.strip_prefix("Https://"))
        .or_else(|| trimmed.strip_prefix("Https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.starts_with(':') {
        return false;
    }
    if let Some(host_port) = authority.rsplit_once(':') {
        if !host_port.1.is_empty()
            && (host_port.1.len() > 5 || !host_port.1.chars().all(|c| c.is_ascii_digit()))
        {
            return false;
        }
    }
    true
}

fn decode_data_url(url: &str) -> Result<(String, Vec<u8>), String> {
    let rest = url
        .strip_prefix("data:")
        .or_else(|| url.strip_prefix("DATA:"))
        .ok_or_else(|| "is not a data: URL".to_owned())?;
    let (meta, payload) = rest
        .split_once(',')
        .ok_or_else(|| "is a malformed data: URL (missing comma)".to_owned())?;
    let is_base64 = meta
        .rsplit(';')
        .next()
        .map(|m| m.trim().eq_ignore_ascii_case("base64"))
        .unwrap_or(false);
    let mime = meta
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let bytes = if is_base64 {
        let cleaned: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
        base64::engine::general_purpose::STANDARD
            .decode(cleaned.as_bytes())
            .or_else(|_| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(cleaned.as_bytes())
            })
            .map_err(|_| "is not valid base64 in its data: URL".to_owned())?
    } else {
        let mut out = Vec::with_capacity(payload.len());
        let bytes = payload.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .map_err(|_| "has an invalid percent escape".to_owned())?;
                out.push(
                    u8::from_str_radix(hex, 16)
                        .map_err(|_| "has an invalid percent escape".to_owned())?,
                );
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        out
    };
    Ok((mime, bytes))
}

/// Resolve one input into raw bytes (for local files and data: URLs) without any network access.
fn read_local_source(value: &str, kind: &str) -> Result<(String, Vec<u8>), String> {
    let lowered = value.trim_start().to_ascii_lowercase();
    let (declared_mime, bytes) = if lowered.starts_with("data:") {
        let (mime, bytes) = decode_data_url(value.trim())?;
        if bytes.is_empty() {
            return Err(format!("{kind} data: URL is empty"));
        }
        (mime, bytes)
    } else {
        if lowered.starts_with("http://") || lowered.starts_with("https://") {
            return Err(format!("{kind} input must be local when staged"));
        }
        let path = Path::new(value);
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("{kind} file '{}' cannot be read: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "{kind} path '{}' is not a regular file",
                path.display()
            ));
        }
        if meta.len() as usize > MAX_MEDIA_BYTES {
            return Err(format!(
                "{kind} file '{}' is over the 200 MB input limit",
                path.display()
            ));
        }
        let bytes = std::fs::read(path)
            .map_err(|e| format!("{kind} file '{}' cannot be read: {e}", path.display()))?;
        if bytes.is_empty() {
            return Err(format!("{kind} file '{}' is empty", path.display()));
        }
        (String::new(), bytes)
    };
    if bytes.len() > MAX_MEDIA_BYTES {
        return Err(format!("{kind} input is over the 200 MB input limit"));
    }
    let sniffed = sniff_for(kind, &bytes).ok_or_else(|| {
        format!(
            "local {kind} input is not a recognized {kind} file (unsupported or unrecognized format, or corrupt content)"
        )
    })?;
    let mime = sniffed.to_owned();
    let _ = declared_mime;
    Ok((mime, bytes))
}

/// Read and validate every local/data input of one job before any upload. Remote inputs pass through.
/// Returned items preserve input order; `index` is the item's position among local items.
pub fn stage_media_batch(
    items: &[(String, String)],
    _task_id: Option<&str>,
) -> Result<Vec<StagedItem>, String> {
    let mut out = Vec::with_capacity(items.len());
    let mut local_index = 0usize;
    for (value, kind) in items {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "a {kind} input is empty; pass a URL or local file path"
            ));
        }
        let low = trimmed.to_ascii_lowercase();
        if low.starts_with("http://") || low.starts_with("https://") {
            if !valid_remote_url(trimmed) {
                return Err(format!("{kind} URL '{trimmed}' is not a valid http(s) URL"));
            }
            out.push(StagedItem {
                index: local_index,
                kind: kind.clone(),
                remote: Some(trimmed.to_owned()),
                mime: String::new(),
                data: Vec::new(),
            });
        } else {
            let (mime, data) = read_local_source(trimmed, kind)?;
            out.push(StagedItem {
                index: local_index,
                kind: kind.clone(),
                remote: None,
                mime,
                data,
            });
            local_index += 1;
        }
    }
    Ok(out)
}

fn inline_data_url(mime: &str, data: &[u8]) -> Result<String, String> {
    if data.len() > INLINE_IMAGE_MAX_BYTES {
        return Err(format!(
            "image is {} bytes, over the {} byte inline limit on the direct route; use an HTTPS URL or the managed route",
            data.len(),
            INLINE_IMAGE_MAX_BYTES
        ));
    }
    Ok(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(data)
    ))
}

/// Publish every staged local input (all were validated before the first upload). Remote inputs pass through.
/// Managed image uploads that hit the free-credit cap fall back to an inline data: URL.
pub fn deliver_staged_media(
    batch: &[StagedItem],
    managed: bool,
    uploader: &mut dyn MediaUploader,
) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(batch.len());
    for item in batch {
        if let Some(url) = &item.remote {
            out.push(url.clone());
            continue;
        }
        if !managed && item.kind == "image" {
            out.push(inline_data_url(&item.mime, &item.data)?);
            continue;
        }
        match uploader.upload(&item.data, &item.mime, &item.kind) {
            Ok(url) => out.push(url),
            Err(err) if managed && item.kind == "image" && err.code == FREE_CREDITS_EXHAUSTED => {
                out.push(inline_data_url(&item.mime, &item.data)?);
            }
            Err(err) => return Err(err.message),
        }
    }
    Ok(out)
}

/// `prepare_media_batch`: validate/stage all inputs, run `check` on the staged audio (managed contract),
/// then upload. Returns fetchable URLs in input order.
pub fn prepare_media_batch(
    items: &[(String, String)],
    managed: bool,
    task_id: Option<&str>,
    uploader: &mut dyn MediaUploader,
) -> Result<Vec<String>, String> {
    let batch = stage_media_batch(items, task_id)?;
    if managed {
        let audio: Vec<(usize, &str, &str, Vec<u8>)> = batch
            .iter()
            .filter(|s| s.kind == "audio" && s.remote.is_none())
            .map(|s| (s.index, s.kind.as_str(), s.mime.as_str(), s.data.clone()))
            .collect();
        check_managed_audio(&audio)?;
    }
    deliver_staged_media(&batch, managed, uploader)
}

/// `references.prepare`: turn reference lists into fetchable URLs, validating every local clip
/// (managed PCM WAV rules included) before the first upload.
pub fn prepare_refs(
    refs: &BTreeMap<String, Vec<String>>,
    managed: bool,
    task_id: Option<&str>,
    uploader: &mut dyn MediaUploader,
) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut items: Vec<(String, String)> = Vec::new();
    let mut layout: Vec<(String, usize)> = Vec::new();
    for kind in KINDS {
        if let Some(values) = refs.get(kind) {
            layout.push((kind.to_owned(), values.len()));
            for v in values {
                items.push((v.clone(), kind.to_owned()));
            }
        }
    }
    let urls = prepare_media_batch(&items, managed, task_id, uploader)?;
    let mut iter = urls.into_iter();
    let mut out = BTreeMap::new();
    for (kind, n) in layout {
        let mut list = Vec::with_capacity(n);
        for _ in 0..n {
            list.push(iter.next().expect("prepare returns one URL per input"));
        }
        out.insert(kind, list);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Media-input specs and request validation (`media_ops.py` + agent layer)
// ---------------------------------------------------------------------------

pub const INFINITALK_FPS: u32 = 25;
pub const INFINITALK_FRAMES: (u32, u32) = (41, 721);
pub const INFINITALK_DEFAULT_FRAMES: u32 = 145;

#[derive(Clone, Debug)]
pub struct MediaSpec {
    pub kind: &'static str,
    pub operation: &'static str,
    pub endpoint: &'static str,
    pub params: &'static [&'static str],
    pub resolutions: &'static [&'static str],
    pub default_resolution: &'static str,
    pub max_source_seconds: Option<u32>,
    pub durations: Option<(u32, u32)>,
    pub requires_image: bool,
    pub note: &'static str,
}

pub const GROK_EDIT: MediaSpec = MediaSpec {
    kind: "video",
    operation: "edit",
    endpoint: "xai/grok-imagine-video/edit-video",
    params: &["resolution"],
    resolutions: &["auto", "480p", "720p"],
    default_resolution: "auto",
    max_source_seconds: Some(8),
    durations: None,
    requires_image: false,
    note: "edit a clip: pass `video_url` (the first 8 s are used, resized to 480p) and describe the edit in `prompt`; the output keeps the source's length and framing",
};

pub const INFINITALK: MediaSpec = MediaSpec {
    kind: "audio",
    operation: "avatar",
    endpoint: "fal-ai/infinitalk",
    params: &["resolution", "duration", "seed"],
    resolutions: &["480p", "720p"],
    default_resolution: "480p",
    max_source_seconds: None,
    durations: Some((2, 28)),
    requires_image: true,
    note: "talking avatar: pass `image_url` (the face) and `audio_url` (the speech, max 600 s); `duration` sets the clip length (2-28 s, default ~6 s) and audio past it is cut",
};

pub fn media_spec(family_id: &str, kind: &str) -> Option<&'static MediaSpec> {
    match (family_id, kind) {
        ("grok-imagine-1.5", "video") => Some(&GROK_EDIT),
        ("infinitalk", "audio") => Some(&INFINITALK),
        _ => None,
    }
}

pub fn spec_summary(spec: &MediaSpec) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("operation".to_owned(), json!(spec.operation));
    out.insert("params".to_owned(), json!(spec.params));
    out.insert("resolutions".to_owned(), json!(spec.resolutions));
    out.insert(
        "default_resolution".to_owned(),
        json!(spec.default_resolution),
    );
    out.insert("note".to_owned(), json!(spec.note));
    if let Some((min, max)) = spec.durations {
        out.insert("min_duration".to_owned(), json!(min));
        out.insert("max_duration".to_owned(), json!(max));
    }
    if spec.requires_image {
        out.insert("requires_image".to_owned(), json!(true));
    }
    out
}

pub fn frames_for_duration(duration: Option<i64>) -> Option<u32> {
    let d = duration?;
    let (lo, hi) = INFINITALK_FRAMES;
    let raw = (d as f64 * INFINITALK_FPS as f64 - 1.0) / 4.0;
    // Python round() is banker's rounding (ties to even).
    let rounded = raw.round_ties_even();
    let frames = 4u32 * (rounded as i64) as u32 + 1;
    Some(frames.clamp(lo, hi))
}

/// Capabilities view of a family plus its declared media-input specs.
pub fn capabilities(family_id: &str, managed: bool, rollout: &RolloutState) -> Map<String, Value> {
    let mut caps = capability_fields(family_id, managed, rollout);
    for kind in ["video", "audio"] {
        if let Some(spec) = media_spec(family_id, kind) {
            let cap = if kind == "video" {
                "video_input"
            } else {
                "audio_input"
            };
            caps.insert(cap.to_owned(), Value::Object(spec_summary(spec)));
        }
    }
    let end_image = family_supports_end_image(family_id);
    let pending = if managed
        && end_image
        && family_end_rollout(family_id)
            .map(|k| !rollout.enabled(Some(k)))
            .unwrap_or(false)
    {
        family_end_rollout(family_id).map(rollout_reason)
    } else {
        None
    };
    caps.insert(
        "supports_end_image".to_owned(),
        json!(end_image && pending.is_none()),
    );
    if let Some(reason) = pending {
        let mut reasons = caps
            .get("unsupported_reasons")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        reasons.insert("end_image_url".to_owned(), json!(reason));
        caps.insert("unsupported_reasons".to_owned(), Value::Object(reasons));
    }
    if let Some(spec) = media_spec(family_id, "audio") {
        caps.insert(
            "default_resolution".to_owned(),
            json!(spec.default_resolution),
        );
    }
    caps
}

pub fn family_supports_end_image(family_id: &str) -> bool {
    matches!(
        family_id,
        "ltx-2.3"
            | "ltx-2.5"
            | "ltx-2.3-fast"
            | "ltx-2.5-pro"
            | "seedance-2.0-mini"
            | "seedance-2.0"
            | "seedance-2.5"
            | "minimax-h3"
            | "minimax-h3-max"
            | "minimax-h3-max-turbo"
            | "gemini-omni-flash"
            | "hailuo-02"
            | "hailuo-02-pro"
            | "luma-ray-3.2"
            | "kling-v3"
            | "kling-v3-pro"
            | "kling-v3-4k"
            | "kling-o3"
            | "kling-v4.5-preview"
            | "wan-3.0"
            | "wan-3.0-prime"
            | "wan-2.7"
            | "happy-wan"
            | "happy-wan-prime"
    )
}

pub fn family_end_rollout(family_id: &str) -> Option<&'static str> {
    if family_id == "kling-v4.5-preview" {
        Some(ROLLOUT_KLING_45_END_FRAME)
    } else {
        None
    }
}

pub fn family_camera_motions(family_id: &str) -> &'static [&'static str] {
    const LTX: &[&str] = &[
        "dolly_in",
        "dolly_out",
        "dolly_left",
        "dolly_right",
        "jib_up",
        "jib_down",
        "static",
        "focus_shift",
    ];
    const H3: &[&str] = &[
        "truck_right",
        "truck_left",
        "pedestal_up",
        "pedestal_down",
        "dolly_in",
        "dolly_out",
        "pan_right",
        "pan_left",
        "tilt_up",
        "tilt_down",
        "roll_right",
        "roll_left",
        "s_curve_forward",
    ];
    match family_id {
        "ltx-2.5" | "ltx-2.5-pro" => LTX,
        "minimax-h3-max-camera" => H3,
        _ => &[],
    }
}

// ---------------------------------------------------------------------------
// Argument validation (`agent/video_gen_provider.py`)
// ---------------------------------------------------------------------------

pub fn checked_media_list(
    name: &str,
    value: Option<&Value>,
) -> Result<Option<Vec<String>>, String> {
    let Some(value) = value else { return Ok(None) };
    if value.is_null() {
        return Ok(None);
    }
    let items: Vec<&Value> = if let Some(s) = value.as_str() {
        vec![value]
            .into_iter()
            .map(|_| {
                let _ = s;
                value
            })
            .collect()
    } else if let Some(arr) = value.as_array() {
        arr.iter().collect()
    } else {
        let type_name = match value {
            Value::Bool(_) => "bool",
            Value::Number(_) => "number",
            Value::Object(_) => "object",
            _ => "value",
        };
        return Err(format!(
            "{name} must be a list of URL or file-path strings, not {type_name}."
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        match item.as_str() {
            Some(s) if !s.trim().is_empty() => out.push(s.trim().to_owned()),
            _ => {
                return Err(format!(
                    "{name}[{i}] is empty or not a string; pass a URL or file path for every entry, or omit {name}."
                ))
            }
        }
    }
    if out.is_empty() {
        Ok(None)
    } else {
        Ok(Some(out))
    }
}

pub fn checked_media_str(name: &str, value: Option<&Value>) -> Result<Option<String>, String> {
    let Some(value) = value else { return Ok(None) };
    if value.is_null() {
        return Ok(None);
    }
    match value.as_str() {
        Some(s) if !s.trim().is_empty() => Ok(Some(s.trim().to_owned())),
        _ => Err(format!(
            "{name} must be a non-empty string; omit it instead of passing an empty value."
        )),
    }
}

fn given(args: &Value, key: &str) -> bool {
    args.get(key).map(|v| !v.is_null()).unwrap_or(false)
}

fn nonblank_value(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(items)) => items
            .iter()
            .any(|v| v.as_str().map(|s| !s.trim().is_empty()).unwrap_or(false)),
        _ => false,
    }
}

pub const MEDIA_TUNABLES: [&str; 8] = [
    "duration",
    "aspect_ratio",
    "resolution",
    "negative_prompt",
    "audio",
    "seed",
    "upscale",
    "prompt",
];
pub const MEDIA_EXCLUSIVE: [&str; 5] = [
    "reference_image_urls",
    "reference_video_urls",
    "reference_audio_urls",
    "end_image_url",
    "camera_motion",
];

fn bounded_int(name: &str, value: &Value, lo: Option<i64>, hi: Option<i64>) -> Result<i64, String> {
    let parsed = match value {
        Value::Bool(_) => return Err(format!("{name} must be a whole number")),
        Value::Number(n) => n
            .as_i64()
            .ok_or_else(|| format!("{name} must be a whole number"))?,
        Value::String(s) => {
            let t = s.trim();
            let digits = t.strip_prefix('-').unwrap_or(t);
            if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
                return Err(format!("{name} must be a whole number"));
            }
            t.parse::<i64>()
                .map_err(|_| format!("{name} must be a whole number"))?
        }
        _ => return Err(format!("{name} must be a whole number")),
    };
    if lo.map(|l| parsed < l).unwrap_or(false) || hi.map(|h| parsed > h).unwrap_or(false) {
        return Err(match (lo, hi) {
            (Some(l), Some(h)) => format!("{name} must be between {l} and {h}, not {parsed}"),
            (Some(l), None) => format!("{name} must be at least {l}, not {parsed}"),
            (None, Some(h)) => format!("{name} must be at most {h}, not {parsed}"),
            _ => format!("{name} must be a whole number"),
        });
    }
    Ok(parsed)
}

/// `check_media_request`: validate `video_url` / `audio_url` / `source_request_id` and the tunables
/// against the model's capability view. Returns normalized fields (empty for non-media calls) or
/// an error message (the tool prefixes "the configured video model cannot ..." for unsupported).
pub fn check_media_request(
    caps: &Map<String, Value>,
    args: &Value,
) -> Result<Map<String, Value>, String> {
    let mut present: Vec<(&str, &str, &str)> = Vec::new();
    for (arg, cap, kind) in [
        ("video_url", "video_input", "video"),
        ("audio_url", "audio_input", "audio"),
    ] {
        if given(args, arg) {
            match args.get(arg).and_then(|v| v.as_str()) {
                Some(s) if !s.trim().is_empty() => present.push((arg, cap, kind)),
                _ => {
                    return Err(format!(
                        "{arg} must be a non-empty string: an HTTPS URL or a local {kind} file path"
                    ))
                }
            }
        }
    }
    if given(args, "source_request_id") {
        match args.get("source_request_id").and_then(|v| v.as_str()) {
            Some(s) if !s.trim().is_empty() => {}
            _ => {
                return Err(
                    "source_request_id must be the non-empty `request_id` of an earlier result"
                        .to_owned(),
                )
            }
        }
    }
    if present.is_empty() {
        if given(args, "source_request_id") {
            return Err("source_request_id only applies together with video_url".to_owned());
        }
        return Ok(Map::new());
    }
    if present.len() > 1 {
        return Err(
            "pass either video_url (edit a clip) or audio_url (talking avatar), not both"
                .to_owned(),
        );
    }
    let (arg, cap, kind) = present[0];
    let Some(spec) = caps.get(cap).and_then(|v| v.as_object()) else {
        return Err(format!(
            "the configured video model cannot take {arg}; the user can pick one that does via `hermes tools` → Video Generation"
        ));
    };
    if given(args, "source_request_id") && kind != "video" {
        return Err("source_request_id only applies together with video_url".to_owned());
    }
    let mut mixed: Vec<&str> = MEDIA_EXCLUSIVE
        .iter()
        .copied()
        .filter(|k| nonblank_value(args.get(*k)))
        .collect();
    if kind == "video" && nonblank_value(args.get("image_url")) {
        mixed.push("image_url");
    }
    if !mixed.is_empty() {
        return Err(format!(
            "{} cannot be combined with {arg}",
            mixed.join(", ")
        ));
    }
    if spec
        .get("requires_image")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && !nonblank_value(args.get("image_url"))
    {
        return Err(format!(
            "image_url (the face to animate) is required with {arg}"
        ));
    }
    let allowed: Vec<&str> = spec
        .get("params")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let mut refused: Vec<String> = Vec::new();
    for key in MEDIA_TUNABLES {
        if allowed.contains(&key) {
            continue;
        }
        if !given(args, key) {
            continue;
        }
        let val = args.get(key);
        if val == Some(&json!("")) {
            continue;
        }
        if (key == "audio" || key == "upscale") && val == Some(&json!(false)) {
            continue;
        }
        refused.push(key.to_owned());
    }
    if !refused.is_empty() {
        let mut sorted = allowed.clone();
        sorted.sort_unstable();
        let supported = if sorted.is_empty() {
            "prompt only".to_owned()
        } else {
            sorted.join(", ")
        };
        return Err(format!(
            "{} not supported with {arg} on this model (supported: {supported})",
            refused.join(", ")
        ));
    }
    let mut out = Map::new();
    out.insert(arg.to_owned(), json!(args[arg].as_str().unwrap().trim()));
    if let Some(src) = args.get("source_request_id").and_then(|v| v.as_str()) {
        out.insert("source_request_id".to_owned(), json!(src.trim()));
    }
    if given(args, "resolution") {
        let resolution = args["resolution"].as_str().unwrap_or("");
        let choices: Vec<&str> = spec
            .get("resolutions")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        let candidate = resolution.trim();
        if !choices.contains(&candidate) {
            return Err(format!(
                "resolution must be one of {} with {arg}, not '{}'",
                choices.join(", "),
                resolution
            ));
        }
        out.insert("resolution".to_owned(), json!(candidate));
    }
    if given(args, "duration") && allowed.contains(&"duration") {
        let lo = spec.get("min_duration").and_then(|v| v.as_i64());
        let hi = spec.get("max_duration").and_then(|v| v.as_i64());
        match bounded_int("duration", &args["duration"], lo, hi) {
            Ok(v) => {
                out.insert("duration".to_owned(), json!(v));
            }
            Err(e) => return Err(format!("{e} with {arg}")),
        }
    }
    if given(args, "seed") && allowed.contains(&"seed") {
        match bounded_int("seed", &args["seed"], Some(0), Some(4_294_967_295)) {
            Ok(v) => {
                out.insert("seed".to_owned(), json!(v));
            }
            Err(e) => return Err(format!("{e} with {arg}")),
        }
    }
    Ok(out)
}

/// `media_ops.build_media_payload`: stage every medium of the job (audio before face for avatars),
/// then build the strict endpoint payload.
pub fn build_media_payload(
    spec: &MediaSpec,
    checked: &Map<String, Value>,
    prompt: &str,
    image_url: Option<&str>,
    managed: bool,
    task_id: Option<&str>,
    uploader: &mut dyn MediaUploader,
) -> Result<Map<String, Value>, String> {
    let params: Vec<&str> = spec.params.to_vec();
    let media: Vec<(String, String)> = if spec.kind == "video" {
        vec![(
            checked
                .get("video_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned(),
            "video".to_owned(),
        )]
    } else {
        vec![
            (
                checked
                    .get("audio_url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned(),
                "audio".to_owned(),
            ),
            ((image_url.unwrap_or("")).to_owned(), "image".to_owned()),
        ]
    };
    let urls = prepare_media_batch(&media, managed, task_id, uploader)?;
    let mut payload = Map::new();
    payload.insert("prompt".to_owned(), json!(prompt));
    if spec.kind == "video" {
        payload.insert("video_url".to_owned(), json!(urls[0]));
        if managed {
            if let Some(src) = checked.get("source_request_id").and_then(|v| v.as_str()) {
                if !src.is_empty() {
                    payload.insert("source_request_id".to_owned(), json!(src));
                }
            }
        }
    } else {
        payload.insert("audio_url".to_owned(), json!(urls[0]));
        payload.insert("image_url".to_owned(), json!(urls[1]));
        if params.contains(&"duration") {
            if let Some(frames) =
                frames_for_duration(checked.get("duration").and_then(|v| v.as_i64()))
            {
                payload.insert("num_frames".to_owned(), json!(frames));
            }
        }
        if params.contains(&"seed") {
            if let Some(seed) = checked.get("seed") {
                payload.insert("seed".to_owned(), seed.clone());
            }
        }
    }
    if let Some(res) = checked.get("resolution") {
        payload.insert("resolution".to_owned(), res.clone());
    }
    Ok(payload)
}

pub fn output_seconds(
    spec: &MediaSpec,
    payload: &Map<String, Value>,
    video: &Value,
) -> Option<f64> {
    if let Some(reported) = video.get("duration").and_then(|v| v.as_f64()) {
        if reported.is_finite() && reported > 0.0 {
            return Some(reported);
        }
    }
    if spec.kind == "audio" {
        let frames = payload
            .get("num_frames")
            .and_then(|v| v.as_u64())
            .unwrap_or(INFINITALK_DEFAULT_FRAMES as u64);
        return Some((frames as f64 / INFINITALK_FPS as f64 * 100.0).round() / 100.0);
    }
    None
}

pub struct SubmitHandle {
    pub request_id: String,
}

pub struct MediaOpOutput {
    pub result: Value,
    pub request_id: String,
}

pub fn run_media_op(
    spec: &MediaSpec,
    payload: &Map<String, Value>,
    submit: &mut dyn FnMut(&str, &Value) -> Result<SubmitHandle, String>,
    wait: &mut dyn FnMut(&SubmitHandle) -> Result<Value, String>,
) -> Result<MediaOpOutput, String> {
    let handle = submit(spec.endpoint, &Value::Object(payload.clone()))?;
    let request_id = handle.request_id.clone();
    let result = wait(&handle)?;
    Ok(MediaOpOutput { result, request_id })
}

// ---------------------------------------------------------------------------
// FAL families + generation orchestration (`plugins/video_gen/fal/__init__.py`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Family {
    pub id: &'static str,
    pub text_endpoint: Option<&'static str>,
    pub image_endpoint: Option<&'static str>,
    pub image_param_key: &'static str,
    pub image_drop_keys: &'static [&'static str],
    pub aspect_ratios: &'static [&'static str],
    pub resolutions: &'static [&'static str],
    pub durations: Option<(u32, u32)>,
    pub duration_enum: &'static [u32],
    pub duration_int: bool,
    pub duration_suffix: &'static str,
    pub default_duration: Option<u32>,
    pub supports_negative: bool,
    pub supports_seed: bool,
    pub audio_key: Option<&'static str>,
    pub camera_param_key: Option<&'static str>,
}

const SIX_ASPECTS: &[&str] = &["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"];

pub fn family(family_id: &str) -> Option<Family> {
    let f = match family_id {
        "ltx-2.3" => Family {
            id: "ltx-2.3",
            text_endpoint: Some("fal-ai/ltx-2.3-22b/text-to-video"),
            image_endpoint: Some("fal-ai/ltx-2.3-22b/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &[],
            resolutions: &[],
            durations: None,
            duration_enum: &[],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: true,
            supports_seed: true,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "ltx-2.5" => Family {
            id: "ltx-2.5",
            text_endpoint: Some("lightricks/ltx-2.5/text-to-video/fast"),
            image_endpoint: Some("lightricks/ltx-2.5/image-to-video/fast"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &["16:9", "9:16"],
            resolutions: &["720p", "1080p", "1440p", "2160p"],
            durations: Some((6, 20)),
            duration_enum: &[6, 8, 10, 12, 14, 16, 18, 20],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: Some("generate_audio"),
            camera_param_key: Some("camera_motion"),
        },
        "ltx-2.3-fast" => Family {
            id: "ltx-2.3-fast",
            text_endpoint: Some("fal-ai/ltx-2.3/text-to-video/fast"),
            image_endpoint: Some("fal-ai/ltx-2.3/image-to-video/fast"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &["16:9", "9:16"],
            resolutions: &["1080p", "1440p", "2160p"],
            durations: Some((6, 20)),
            duration_enum: &[6, 8, 10, 12, 14, 16, 18, 20],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "ltx-2.5-pro" => Family {
            id: "ltx-2.5-pro",
            text_endpoint: Some("lightricks/ltx-2.5/text-to-video/pro"),
            image_endpoint: Some("lightricks/ltx-2.5/image-to-video/pro"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &["16:9", "9:16"],
            resolutions: &["720p", "1080p"],
            durations: Some((6, 10)),
            duration_enum: &[6, 8, 10],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: Some("generate_audio"),
            camera_param_key: Some("camera_motion"),
        },
        "pixverse-v6" => Family {
            id: "pixverse-v6",
            text_endpoint: Some("fal-ai/pixverse/v6/text-to-video"),
            image_endpoint: Some("fal-ai/pixverse/v6/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &[],
            resolutions: &["360p", "540p", "720p", "1080p"],
            durations: Some((1, 15)),
            duration_enum: &[],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: true,
            supports_seed: true,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "seedance-2.0-mini" => Family {
            id: "seedance-2.0-mini",
            text_endpoint: Some("bytedance/seedance-2.0/mini/text-to-video"),
            image_endpoint: Some("bytedance/seedance-2.0/mini/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: SIX_ASPECTS,
            resolutions: &["480p", "720p"],
            durations: Some((4, 15)),
            duration_enum: &[],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "veo3.1" => Family {
            id: "veo3.1",
            text_endpoint: Some("fal-ai/veo3.1"),
            image_endpoint: Some("fal-ai/veo3.1/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &["16:9", "9:16"],
            resolutions: &["720p", "1080p", "4k"],
            durations: Some((4, 8)),
            duration_enum: &[4, 6, 8],
            duration_int: false,
            duration_suffix: "s",
            default_duration: None,
            supports_negative: true,
            supports_seed: true,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "seedance-2.0" => Family {
            id: "seedance-2.0",
            text_endpoint: Some("bytedance/seedance-2.0/text-to-video"),
            image_endpoint: Some("bytedance/seedance-2.0/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: SIX_ASPECTS,
            resolutions: &["480p", "720p", "1080p"],
            durations: Some((4, 15)),
            duration_enum: &[],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "seedance-2.5" => Family {
            id: "seedance-2.5",
            text_endpoint: Some("bytedance/seedance-2.5/text-to-video"),
            image_endpoint: Some("bytedance/seedance-2.5/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: SIX_ASPECTS,
            resolutions: &["480p", "720p"],
            durations: Some((4, 30)),
            duration_enum: &[],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "minimax-h3" => Family {
            id: "minimax-h3",
            text_endpoint: Some("minimax/h3/text-to-video"),
            image_endpoint: Some("minimax/h3/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: SIX_ASPECTS,
            resolutions: &["768P", "2K", "4K"],
            durations: Some((5, 15)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: None,
            camera_param_key: None,
        },
        "minimax-h3-max" => Family {
            id: "minimax-h3-max",
            text_endpoint: Some("minimax/h3-max/text-to-video"),
            image_endpoint: Some("minimax/h3-max/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: SIX_ASPECTS,
            resolutions: &["480P", "768P"],
            durations: Some((5, 15)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: true,
            audio_key: None,
            camera_param_key: None,
        },
        "minimax-h3-max-turbo" => Family {
            id: "minimax-h3-max-turbo",
            text_endpoint: Some("minimax/h3-max-turbo/text-to-video"),
            image_endpoint: Some("minimax/h3-max-turbo/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: SIX_ASPECTS,
            resolutions: &["480P", "768P", "1080P"],
            durations: Some((5, 15)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: true,
            audio_key: None,
            camera_param_key: None,
        },
        "minimax-h3-max-camera" => Family {
            id: "minimax-h3-max-camera",
            text_endpoint: None,
            image_endpoint: Some("minimax/h3-max/camera-controls"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &[],
            resolutions: &["480P", "768P", "1080P"],
            durations: Some((1, 15)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: true,
            audio_key: None,
            camera_param_key: Some("free_camera_preset"),
        },
        "flux-3" => Family {
            id: "flux-3",
            text_endpoint: Some("blackforestlabs/flux-3/text-to-video"),
            image_endpoint: Some("blackforestlabs/flux-3/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &["21:9", "2:1", "16:9", "4:3", "1:1", "3:4", "9:16"],
            resolutions: &["720p", "1080p"],
            durations: Some((5, 20)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "grok-imagine-1.5" => Family {
            id: "grok-imagine-1.5",
            text_endpoint: Some("xai/grok-imagine-video/v1.5/text-to-video"),
            image_endpoint: Some("xai/grok-imagine-video/v1.5/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: &["16:9", "4:3", "3:2", "1:1", "2:3", "3:4", "9:16"],
            resolutions: &["480p", "720p", "1080p"],
            durations: Some((1, 15)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: None,
            camera_param_key: None,
        },
        "gemini-omni-flash" => Family {
            id: "gemini-omni-flash",
            text_endpoint: Some("google/gemini-omni-flash/v1.1/text-to-video"),
            image_endpoint: Some("google/gemini-omni-flash/v1.1/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &["16:9", "9:16"],
            resolutions: &["360p", "720p", "1080p", "4k"],
            durations: Some((3, 10)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: None,
            camera_param_key: None,
        },
        "hailuo-2.3-pro" => Family {
            id: "hailuo-2.3-pro",
            text_endpoint: Some("fal-ai/minimax/hailuo-2.3/pro/text-to-video"),
            image_endpoint: Some("fal-ai/minimax/hailuo-2.3/pro/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &[],
            resolutions: &[],
            durations: None,
            duration_enum: &[],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: None,
            camera_param_key: None,
        },
        "hailuo-02" => Family {
            id: "hailuo-02",
            text_endpoint: Some("fal-ai/minimax/hailuo-02/standard/text-to-video"),
            image_endpoint: Some("fal-ai/minimax/hailuo-02/standard/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &[],
            resolutions: &[],
            durations: Some((6, 10)),
            duration_enum: &[6, 10],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: None,
            camera_param_key: None,
        },
        "hailuo-02-pro" => Family {
            id: "hailuo-02-pro",
            text_endpoint: Some("fal-ai/minimax/hailuo-02/pro/text-to-video"),
            image_endpoint: Some("fal-ai/minimax/hailuo-02/pro/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &[],
            resolutions: &[],
            durations: None,
            duration_enum: &[],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: None,
            camera_param_key: None,
        },
        "grok-imagine" => Family {
            id: "grok-imagine",
            text_endpoint: Some("xai/grok-imagine-video/text-to-video"),
            image_endpoint: Some("xai/grok-imagine-video/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: &["16:9", "4:3", "3:2", "1:1", "2:3", "3:4", "9:16"],
            resolutions: &["480p", "720p"],
            durations: Some((1, 15)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: None,
            camera_param_key: None,
        },
        "luma-ray-3.2" => Family {
            id: "luma-ray-3.2",
            text_endpoint: Some("luma/agent/ray/v3.2/text-to-video"),
            image_endpoint: Some("luma/agent/ray/v3.2/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: SIX_ASPECTS,
            resolutions: &["540p", "720p", "1080p"],
            durations: Some((5, 10)),
            duration_enum: &[5, 10],
            duration_int: false,
            duration_suffix: "s",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: None,
            camera_param_key: None,
        },
        "kling-v3" => Family {
            id: "kling-v3",
            text_endpoint: Some("fal-ai/kling-video/v3/standard/text-to-video"),
            image_endpoint: Some("fal-ai/kling-video/v3/standard/image-to-video"),
            image_param_key: "start_image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: &["16:9", "9:16", "1:1"],
            resolutions: &[],
            durations: Some((3, 15)),
            duration_enum: &[],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: true,
            supports_seed: false,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "kling-v3-pro" => Family {
            id: "kling-v3-pro",
            text_endpoint: Some("fal-ai/kling-video/v3/pro/text-to-video"),
            image_endpoint: Some("fal-ai/kling-video/v3/pro/image-to-video"),
            image_param_key: "start_image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: &["16:9", "9:16", "1:1"],
            resolutions: &[],
            durations: Some((3, 15)),
            duration_enum: &[],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: true,
            supports_seed: false,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "kling-v3-4k" => Family {
            id: "kling-v3-4k",
            text_endpoint: Some("fal-ai/kling-video/v3/4k/text-to-video"),
            image_endpoint: Some("fal-ai/kling-video/v3/4k/image-to-video"),
            image_param_key: "start_image_url",
            image_drop_keys: &[],
            aspect_ratios: &["16:9", "9:16", "1:1"],
            resolutions: &[],
            durations: Some((3, 15)),
            duration_enum: &[],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: true,
            supports_seed: true,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "kling-o3" => Family {
            id: "kling-o3",
            text_endpoint: Some("fal-ai/kling-video/o3/standard/text-to-video"),
            image_endpoint: Some("fal-ai/kling-video/o3/standard/image-to-video"),
            image_param_key: "start_image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: &["16:9", "9:16", "1:1"],
            resolutions: &[],
            durations: Some((3, 15)),
            duration_enum: &[],
            duration_int: false,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: Some("generate_audio"),
            camera_param_key: None,
        },
        "kling-v4.5-preview" => Family {
            id: "kling-v4.5-preview",
            text_endpoint: Some("kling/v4.5-preview/text-to-video"),
            image_endpoint: Some("kling/v4.5-preview/image-to-video"),
            image_param_key: "start_image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: &["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"],
            resolutions: &["480p", "1080p"],
            durations: Some((3, 45)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: Some(10),
            supports_negative: false,
            supports_seed: false,
            audio_key: None,
            camera_param_key: None,
        },
        "wan-3.0" => Family {
            id: "wan-3.0",
            text_endpoint: Some("alibaba/wan-3.0/text-to-video"),
            image_endpoint: Some("alibaba/wan-3.0/image-to-video"),
            image_param_key: "start_image_url",
            image_drop_keys: &[],
            aspect_ratios: &["16:9", "4:3", "1:1", "3:4", "9:16"],
            resolutions: &["480p", "720p", "1080p"],
            durations: Some((2, 30)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: true,
            audio_key: Some("audio"),
            camera_param_key: None,
        },
        "wan-3.0-prime" => Family {
            id: "wan-3.0-prime",
            text_endpoint: Some("alibaba/wan-3.0-prime/text-to-video"),
            image_endpoint: Some("alibaba/wan-3.0-prime/image-to-video"),
            image_param_key: "start_image_url",
            image_drop_keys: &[],
            aspect_ratios: &["16:9", "4:3", "1:1", "3:4", "9:16"],
            resolutions: &["480p", "720p", "1080p"],
            durations: Some((2, 30)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: true,
            audio_key: Some("audio"),
            camera_param_key: None,
        },
        "wan-2.7" => Family {
            id: "wan-2.7",
            text_endpoint: Some("fal-ai/wan/v2.7/text-to-video"),
            image_endpoint: Some("fal-ai/wan/v2.7/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: &["16:9", "9:16", "1:1", "4:3", "3:4"],
            resolutions: &["720p", "1080p"],
            durations: Some((2, 15)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: true,
            supports_seed: true,
            audio_key: None,
            camera_param_key: None,
        },
        "wan-2.6" => Family {
            id: "wan-2.6",
            text_endpoint: None,
            image_endpoint: None,
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &[],
            resolutions: &[],
            durations: Some((5, 10)),
            duration_enum: &[5, 10],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: None,
            camera_param_key: None,
        },
        "happy-horse" => Family {
            id: "happy-horse",
            text_endpoint: Some("alibaba/happy-horse/v1.1/text-to-video"),
            image_endpoint: Some("alibaba/happy-horse/v1.1/image-to-video"),
            image_param_key: "image_url",
            image_drop_keys: &["aspect_ratio"],
            aspect_ratios: &[
                "16:9", "9:16", "1:1", "4:3", "3:4", "21:9", "9:21", "5:4", "4:5",
            ],
            resolutions: &["720p", "1080p"],
            durations: Some((3, 15)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: true,
            audio_key: None,
            camera_param_key: None,
        },
        "happy-wan" => Family {
            id: "happy-wan",
            text_endpoint: Some("alibaba/happy-wan/text-to-video"),
            image_endpoint: Some("alibaba/happy-wan/image-to-video"),
            image_param_key: "start_image_url",
            image_drop_keys: &[],
            aspect_ratios: SIX_ASPECTS,
            resolutions: &["480p", "720p", "1080p"],
            durations: Some((2, 45)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: Some("audio"),
            camera_param_key: None,
        },
        "happy-wan-prime" => Family {
            id: "happy-wan-prime",
            text_endpoint: Some("alibaba/happy-wan/prime/text-to-video"),
            image_endpoint: Some("alibaba/happy-wan/prime/image-to-video"),
            image_param_key: "start_image_url",
            image_drop_keys: &[],
            aspect_ratios: SIX_ASPECTS,
            resolutions: &["480p", "720p", "1080p"],
            durations: Some((2, 45)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: false,
            audio_key: Some("audio"),
            camera_param_key: None,
        },
        "infinitalk" => Family {
            id: "infinitalk",
            text_endpoint: None,
            image_endpoint: None,
            image_param_key: "image_url",
            image_drop_keys: &[],
            aspect_ratios: &[],
            resolutions: &["480p", "720p"],
            durations: Some((2, 28)),
            duration_enum: &[],
            duration_int: true,
            duration_suffix: "",
            default_duration: None,
            supports_negative: false,
            supports_seed: true,
            audio_key: None,
            camera_param_key: None,
        },
        _ => return None,
    };
    Some(f)
}

pub fn all_family_ids() -> Vec<&'static str> {
    vec![
        "ltx-2.3",
        "ltx-2.5",
        "ltx-2.3-fast",
        "ltx-2.5-pro",
        "pixverse-v6",
        "seedance-2.0-mini",
        "veo3.1",
        "seedance-2.0",
        "seedance-2.5",
        "minimax-h3",
        "minimax-h3-max",
        "minimax-h3-max-turbo",
        "minimax-h3-max-camera",
        "flux-3",
        "grok-imagine-1.5",
        "gemini-omni-flash",
        "hailuo-2.3-pro",
        "hailuo-02",
        "hailuo-02-pro",
        "grok-imagine",
        "luma-ray-3.2",
        "kling-v3",
        "kling-v3-pro",
        "kling-v3-4k",
        "kling-o3",
        "kling-v4.5-preview",
        "wan-3.0",
        "wan-3.0-prime",
        "wan-2.7",
        "wan-2.6",
        "happy-horse",
        "happy-wan",
        "happy-wan-prime",
        "infinitalk",
    ]
}

fn clamp_duration(fam: &Family, duration: Option<i64>, resolution: Option<&str>) -> Option<i64> {
    let d = duration?;
    let mut clamped = if !fam.duration_enum.is_empty() {
        fam.duration_enum
            .iter()
            .map(|x| *x as i64)
            .min_by_key(|x| ((x - d).abs(), *x))
            .unwrap_or(d)
    } else if let Some((min, max)) = fam.durations {
        d.clamp(min as i64, max as i64)
    } else {
        d
    };
    if fam.id == "ltx-2.5" && matches!(resolution, Some("1440p") | Some("2160p")) && clamped > 10 {
        clamped = 10;
    }
    Some(clamped)
}

fn build_payload(
    fam: &Family,
    prompt: &str,
    image_url: Option<&str>,
    duration: Option<i64>,
    aspect_ratio: Option<&str>,
    resolution: Option<&str>,
    negative_prompt: Option<&str>,
    audio: Option<bool>,
    seed: Option<i64>,
    end_image_url: Option<&str>,
    camera_motion: Option<&str>,
) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("prompt".to_owned(), json!(prompt));
    if let Some(image) = image_url {
        payload.insert(fam.image_param_key.to_owned(), json!(image));
    }
    let resolved_res = resolution.map(|r| match (fam.id, r) {
        ("ltx-2.5", "2k") => "1440p",
        ("ltx-2.5", "4k") => "2160p",
        _ => r,
    });
    if let Some(d) = clamp_duration(fam, duration, resolved_res) {
        let value = if fam.duration_int {
            json!(d)
        } else {
            json!(format!("{d}{}", fam.duration_suffix))
        };
        payload.insert("duration".to_owned(), value);
    } else if let Some(def) = fam.default_duration {
        if fam.duration_int {
            payload.insert("duration".to_owned(), json!(def));
        }
    }
    if let Some(aspect) = aspect_ratio {
        if !image_url
            .map(|_| fam.image_drop_keys.contains(&"aspect_ratio"))
            .unwrap_or(false)
            && !fam.aspect_ratios.is_empty()
            && fam.aspect_ratios.contains(&aspect)
        {
            payload.insert("aspect_ratio".to_owned(), json!(aspect));
        }
    }
    if let Some(res) = resolved_res {
        if fam.resolutions.contains(&res) {
            payload.insert("resolution".to_owned(), json!(res));
        }
    }
    if let (Some(neg), true) = (negative_prompt, fam.supports_negative) {
        payload.insert("negative_prompt".to_owned(), json!(neg));
    }
    if let (Some(a), Some(key)) = (audio, fam.audio_key) {
        payload.insert(key.to_owned(), json!(a));
    }
    if let (Some(s), true) = (seed, fam.supports_seed) {
        payload.insert("seed".to_owned(), json!(s));
    }
    if let Some(end) = end_image_url {
        payload.insert("end_image_url".to_owned(), json!(end));
    }
    if let (Some(m), Some(key)) = (camera_motion, fam.camera_param_key) {
        payload.insert(key.to_owned(), json!(m));
    }
    payload
}

fn fal_error(error: String, error_type: &str, prompt: &str, model: &str) -> Value {
    json!({
        "success": false, "video": null, "error": error, "error_type": error_type,
        "model": model, "prompt": prompt, "aspect_ratio": "", "provider": "fal",
    })
}

fn input_refusal(
    family_id: &str,
    fus: &Family,
    image_url: Option<&str>,
    end_image_url: Option<&str>,
    camera_motion: Option<&str>,
    managed: bool,
    rollout: &RolloutState,
) -> Option<(String, &'static str)> {
    let takes_end = family_supports_end_image(family_id)
        && (!managed || rollout.enabled(family_end_rollout(family_id)));
    if end_image_url.is_some() {
        if managed && family_supports_end_image(family_id) {
            if let Some(key) = family_end_rollout(family_id) {
                if !rollout.enabled(Some(key)) {
                    return Some((
                        format!(
                            "FAL family {family_id}: end_image_url — {}.",
                            rollout_reason(key)
                        ),
                        "end_image_pending_rollout",
                    ));
                }
            }
        }
        if !takes_end {
            let takes: Vec<&str> = all_family_ids()
                .into_iter()
                .filter(|fid| {
                    family_supports_end_image(fid)
                        && (!managed || rollout.enabled(family_end_rollout(fid)))
                })
                .collect();
            return Some((
                format!(
                    "FAL family {family_id} does not take an end frame (end_image_url). Leave it out, or pick a family that does in `hermes tools` → Video Generation: {}.",
                    takes.join(", ")
                ),
                "end_image_unsupported",
            ));
        }
        if image_url.is_none() {
            return Some((
                "end_image_url needs image_url: an end frame pins the last frame of an image-to-video job.".to_owned(),
                "end_image_without_start",
            ));
        }
    }
    let motions = family_camera_motions(fus.id);
    if let Some(m) = camera_motion {
        if motions.is_empty() {
            let takes: Vec<&str> = all_family_ids()
                .into_iter()
                .filter(|fid| !family_camera_motions(fid).is_empty())
                .collect();
            return Some((
                format!(
                    "FAL family {family_id} has no camera controls (camera_motion). Families that do: {}.",
                    takes.join(", ")
                ),
                "camera_motion_unsupported",
            ));
        }
        if !motions.contains(&m) {
            return Some((
                format!(
                    "camera_motion '{m}' is not one of {family_id}'s: {}.",
                    motions.join(", ")
                ),
                "invalid_camera_motion",
            ));
        }
    }
    None
}

fn parse_optional_int(value: Option<&Value>) -> Result<Option<i64>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| "must be a whole number".to_owned()),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Ok(None);
            }
            t.parse::<i64>()
                .map(Some)
                .map_err(|_| "must be a whole number".to_owned())
        }
        _ => Err("must be a whole number".to_owned()),
    }
}

fn extract_video_url(result: &Value) -> (Value, Option<String>) {
    let video = result.get("video").cloned().unwrap_or(Value::Null);
    let url = match &video {
        Value::String(s) => Some(s.clone()),
        Value::Object(m) => m.get("url").and_then(|v| v.as_str()).map(|s| s.to_owned()),
        _ => None,
    }
    .filter(|s| !s.is_empty());
    (video, url)
}

fn video_failure(model: &str, prompt: &str, error: String, error_type: &str) -> Value {
    fal_error(error, error_type, prompt, model)
}

/// Direct provider call mirroring `FALVideoGenProvider.generate`: validates every input before
/// any upload, routes reference jobs to the family's reference endpoint, supports media-input
/// operations (clip edit / talking avatar), and submits through the supplied transport.
#[allow(clippy::too_many_arguments)]
pub fn generate_fal(
    model: Option<&str>,
    prompt: &str,
    args: &Value,
    managed: bool,
    rollout: &RolloutState,
    uploader: &mut dyn MediaUploader,
    submit: &mut dyn FnMut(&str, &Value) -> Result<SubmitHandle, String>,
    wait: &mut dyn FnMut(&SubmitHandle) -> Result<Value, String>,
) -> Value {
    let requested = model.unwrap_or("pixverse-v6");
    let Some(fus) = family(requested) else {
        return video_failure(
            requested,
            prompt,
            format!("Unknown FAL video family '{requested}'. Run `hermes tools` → Video Generation to pick one."),
            "invalid_model",
        );
    };
    let family_id = fus.id;
    let prompt = prompt.trim();
    let has_media_arg = ["video_url", "audio_url", "source_request_id"]
        .iter()
        .any(|k| given(args, k));
    if has_media_arg {
        return generate_fal_media(&fus, prompt, args, managed, rollout, uploader, submit, wait);
    }
    let image_url_norm = args
        .get("image_url")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let (end_image_norm, camera_norm) = match (
        checked_media_str("end_image_url", args.get("end_image_url")),
        checked_media_str("camera_motion", args.get("camera_motion")),
    ) {
        (Ok(e), Ok(c)) => (e, c),
        (Err(e), _) | (_, Err(e)) => {
            return video_failure(family_id, prompt, e, "invalid_media_argument")
        }
    };
    let mut refs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for kind in KINDS {
        match checked_media_list(tool_key(kind), args.get(tool_key(kind))) {
            Ok(Some(items)) => {
                refs.insert(kind.to_owned(), items);
            }
            Ok(None) => {}
            Err(e) => return video_failure(family_id, prompt, e, "invalid_media_argument"),
        }
    }
    if family_id == "infinitalk" {
        if let Some((e, t)) = input_refusal(
            family_id,
            &fus,
            image_url_norm.as_deref(),
            end_image_norm.as_deref(),
            camera_norm.as_deref(),
            managed,
            rollout,
        ) {
            return video_failure(family_id, prompt, e, t);
        }
        return video_failure(
            family_id,
            prompt,
            format!("FAL family {family_id}: audio_url (the speech) and image_url (the face) are required for a talking avatar."),
            "invalid_request",
        );
    }
    let duration = match parse_optional_int(args.get("duration")) {
        Ok(d) => d,
        Err(e) => {
            return video_failure(
                family_id,
                prompt,
                format!("duration {e}"),
                "invalid_request",
            )
        }
    };
    let resolution = args
        .get("resolution")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "720p".to_owned());
    let aspect_ratio = args
        .get("aspect_ratio")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "16:9".to_owned());
    if let Some((e, t)) = refusal(
        family_id,
        &refs,
        managed,
        rollout,
        image_url_norm.as_deref(),
        end_image_norm.as_deref(),
        camera_norm.as_deref(),
        duration,
        None,
    ) {
        return video_failure(family_id, prompt, e, &t);
    }
    let modality_used = if !refs.is_empty() {
        "reference"
    } else if image_url_norm.is_some() {
        "image"
    } else {
        "text"
    };
    let endpoint = if !refs.is_empty() {
        reference_endpoint(family_id).unwrap_or("")
    } else {
        match modality_used {
            "image" => fus.image_endpoint.unwrap_or(""),
            _ => fus.text_endpoint.unwrap_or(""),
        }
    };
    if endpoint.is_empty() {
        return video_failure(
            family_id,
            prompt,
            format!("FAL family {family_id} has no {modality_used} endpoint."),
            "modality_unsupported",
        );
    }
    if prompt.is_empty() {
        return video_failure(
            family_id,
            prompt,
            "prompt is required.".to_owned(),
            "missing_prompt",
        );
    }
    if let Some((e, t)) = input_refusal(
        family_id,
        &fus,
        image_url_norm.as_deref(),
        end_image_norm.as_deref(),
        camera_norm.as_deref(),
        managed,
        rollout,
    ) {
        return video_failure(family_id, prompt, e, t);
    }
    let refs = if !refs.is_empty() {
        match prepare_refs(&refs, managed, None, uploader) {
            Ok(r) => r,
            Err(e) => return video_failure(family_id, prompt, e, "invalid_reference_input"),
        }
    } else {
        refs
    };
    let (image_url_norm, end_image_norm) = if let Some(image) = image_url_norm {
        let mut media = vec![(image, "image".to_owned())];
        if let Some(end) = &end_image_norm {
            media.push((end.clone(), "image".to_owned()));
        }
        match prepare_media_batch(&media, managed, None, uploader) {
            Ok(mut urls) => {
                let end = if urls.len() > 1 {
                    Some(urls.remove(1))
                } else {
                    None
                };
                (Some(urls.remove(0)), end)
            }
            Err(e) => return video_failure(family_id, prompt, e, "invalid_input_image"),
        }
    } else {
        (None, None)
    };
    let negative_prompt = args.get("negative_prompt").and_then(|v| v.as_str());
    let audio_flag = args.get("audio").and_then(|v| v.as_bool());
    let seed = match parse_optional_int(args.get("seed")) {
        Ok(s) => s,
        Err(e) => return video_failure(family_id, prompt, format!("seed {e}"), "invalid_request"),
    };
    let mut payload = build_payload(
        &fus,
        prompt,
        image_url_norm.as_deref(),
        duration,
        Some(&aspect_ratio),
        Some(&resolution),
        negative_prompt,
        audio_flag,
        seed,
        end_image_norm.as_deref(),
        camera_norm.as_deref(),
    );
    for (k, v) in payload_fields(family_id, &refs, managed) {
        payload.insert(k, json!(v));
    }
    let handle = match submit(endpoint, &Value::Object(payload.clone())) {
        Ok(h) => h,
        Err(e) => {
            return video_failure(
                family_id,
                prompt,
                format!("FAL video generation failed: {e}"),
                "api_error",
            )
        }
    };
    let request_id = handle.request_id.clone();
    let result = match wait(&handle) {
        Ok(r) => r,
        Err(e) => {
            return video_failure(
                family_id,
                prompt,
                format!("FAL video generation failed: {e}"),
                "api_error",
            )
        }
    };
    let (video, url) = extract_video_url(&result);
    let Some(url) = url else {
        return video_failure(
            family_id,
            prompt,
            "FAL returned no video URL in response".to_owned(),
            "empty_response",
        );
    };
    let aspect_out: &str = if payload.contains_key("aspect_ratio") {
        aspect_ratio.as_str()
    } else {
        ""
    };
    let mut out = Map::new();
    out.insert("success".to_owned(), json!(true));
    out.insert("video".to_owned(), json!(url));
    out.insert("model".to_owned(), json!(family_id));
    out.insert("prompt".to_owned(), json!(prompt));
    out.insert("modality".to_owned(), json!(modality_used));
    out.insert("aspect_ratio".to_owned(), json!(aspect_out));
    let duration_out: i64 = payload
        .get("duration")
        .and_then(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<i64>()
                .ok(),
            _ => None,
        })
        .unwrap_or(0);
    out.insert("duration".to_owned(), json!(duration_out));
    out.insert("provider".to_owned(), json!("fal"));
    out.insert("endpoint".to_owned(), json!(endpoint));
    out.insert("upscaled".to_owned(), json!(false));
    if !request_id.is_empty() {
        out.insert("request_id".to_owned(), json!(request_id));
    }
    if let Some(obj) = video.as_object() {
        for k in ["file_size", "content_type"] {
            if let Some(v) = obj.get(k) {
                out.insert(k.to_owned(), v.clone());
            }
        }
    }
    Value::Object(out)
}

#[allow(clippy::too_many_arguments)]
fn generate_fal_media(
    fus: &Family,
    prompt: &str,
    args: &Value,
    managed: bool,
    rollout: &RolloutState,
    uploader: &mut dyn MediaUploader,
    submit: &mut dyn FnMut(&str, &Value) -> Result<SubmitHandle, String>,
    wait: &mut dyn FnMut(&SubmitHandle) -> Result<Value, String>,
) -> Value {
    let family_id = fus.id;
    let caps = capabilities(family_id, managed, rollout);
    let checked = match check_media_request(&caps, args) {
        Ok(c) => c,
        Err(error) => {
            let kind = if given(args, "video_url") {
                "video"
            } else {
                "audio"
            };
            if error.starts_with("the configured video model cannot") {
                let able: Vec<&str> = all_family_ids()
                    .into_iter()
                    .filter(|fid| media_spec(fid, kind).is_some())
                    .collect();
                let what = if kind == "video" {
                    "edit a source video (video_url)"
                } else {
                    "take driving audio (audio_url)"
                };
                return video_failure(
                    family_id,
                    prompt,
                    format!(
                        "FAL family {family_id} cannot {what}. Families that can: {} (set via `hermes tools` → Video Generation).",
                        able.join(", ")
                    ),
                    "modality_unsupported",
                );
            }
            return video_failure(
                family_id,
                prompt,
                format!("FAL family {family_id}: {error}."),
                "invalid_request",
            );
        }
    };
    let kind = if checked.contains_key("video_url") {
        "video"
    } else {
        "audio"
    };
    let Some(spec) = media_spec(family_id, kind) else {
        return video_failure(
            family_id,
            prompt,
            format!("FAL family {family_id} declares no spec for this input."),
            "invalid_request",
        );
    };
    if prompt.is_empty() {
        return video_failure(
            family_id,
            prompt,
            "prompt is required.".to_owned(),
            "missing_prompt",
        );
    }
    let image_url = args
        .get("image_url")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let payload = match build_media_payload(
        spec,
        &checked,
        prompt,
        image_url.as_deref(),
        managed,
        None,
        uploader,
    ) {
        Ok(p) => p,
        Err(e) => return video_failure(family_id, prompt, e, "invalid_input_media"),
    };
    let op = match run_media_op(spec, &payload, submit, wait) {
        Ok(o) => o,
        Err(e) => {
            return video_failure(
                family_id,
                prompt,
                format!("FAL video generation failed: {e}"),
                "api_error",
            )
        }
    };
    let (video, url) = extract_video_url(&op.result);
    let Some(url) = url else {
        return video_failure(
            family_id,
            prompt,
            "FAL returned no video URL in response".to_owned(),
            "empty_response",
        );
    };
    let seconds = output_seconds(spec, &payload, &video);
    let mut out = Map::new();
    out.insert("success".to_owned(), json!(true));
    out.insert("video".to_owned(), json!(url));
    out.insert("model".to_owned(), json!(family_id));
    out.insert("prompt".to_owned(), json!(prompt));
    out.insert("modality".to_owned(), json!(spec.kind));
    out.insert("aspect_ratio".to_owned(), json!(""));
    out.insert(
        "duration".to_owned(),
        json!(seconds.map(|s| s.round() as i64).unwrap_or(0)),
    );
    out.insert("provider".to_owned(), json!("fal"));
    out.insert("endpoint".to_owned(), json!(spec.endpoint));
    out.insert("operation".to_owned(), json!(spec.operation));
    out.insert("upscaled".to_owned(), json!(false));
    if !op.request_id.is_empty() {
        out.insert("request_id".to_owned(), json!(op.request_id));
    }
    if let Some(s) = seconds {
        out.insert("duration_seconds".to_owned(), json!(s));
    }
    if let Some(obj) = video.as_object() {
        for k in ["file_size", "content_type"] {
            if let Some(v) = obj.get(k) {
                out.insert(k.to_owned(), v.clone());
            }
        }
    }
    Value::Object(out)
}
