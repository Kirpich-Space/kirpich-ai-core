//! Native KAIC video rendering from a bounded FFmpeg edit plan.
use crate::{agent::WorkspaceGuard, network::Cancel, process};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const INPUT_FORMATS: &str = "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,mpegts,avi";
const AUDIO_FORMATS: &str = "wav,mp3,flac,ogg,aac,mov,mp4,m4a,matroska,webm";
const MAX_PLAN: u64 = 64 * 1024;
const MAX_CLIPS: usize = 16;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    width: u32,
    height: u32,
    fps: u32,
    #[serde(default)]
    fade_seconds: f64,
    #[serde(default)]
    edge_fade_seconds: f64,
    #[serde(default)]
    normalize_audio: bool,
    #[serde(default)]
    framing: Framing,
    #[serde(default)]
    look: Look,
    music: Option<Music>,
    clips: Vec<Clip>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clip {
    file: String,
    start: f64,
    end: f64,
    framing: Option<Framing>,
    look: Option<Look>,
    transition: Option<Transition>,
    #[serde(default)]
    gain_db: f64,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Framing {
    #[default]
    Fit,
    Fill,
}

impl Framing {
    fn filters(self, width: u32, height: u32, look: Look) -> String {
        let aspect = format!("{width}/{height}");
        let source_aspect = "iw/ih*if(gt(sar,0),sar,1)";
        let grade = look.filters();
        match self {
            Self::Fit => format!(
                "scale=w='if(gte({source_aspect},{aspect}),{width},max(2,trunc({height}*{source_aspect}/2)*2))':h='if(gte({source_aspect},{aspect}),max(2,trunc({width}/({source_aspect})/2)*2),{height})':flags=lanczos{grade},pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"
            ),
            Self::Fill => format!(
                "crop=w='min(iw,ih*{aspect}/if(gt(sar,0),sar,1))':h='min(ih,iw*if(gt(sar,0),sar,1)/({aspect}))':exact=1,scale={width}:{height}:flags=lanczos{grade}"
            ),
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Look {
    #[default]
    Natural,
    Film,
    Warm,
    Cool,
    Monochrome,
}

impl Look {
    fn filters(self) -> &'static str {
        match self {
            Self::Natural => "",
            Self::Film => {
                ",curves=master='0/0.02 0.23/0.19 0.50/0.50 0.77/0.81 1/0.975',eq=saturation=0.92"
            }
            Self::Warm => {
                ",colorbalance=rs=0.015:bs=-0.015:rh=0.035:bh=-0.03:pl=1,eq=saturation=0.94"
            }
            Self::Cool => {
                ",colorbalance=rs=-0.025:bs=0.03:rh=-0.012:bh=0.012:pl=1,eq=saturation=0.9"
            }
            Self::Monochrome => ",hue=s=0,eq=contrast=1.08",
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Transition {
    kind: TransitionKind,
    seconds: f64,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TransitionKind {
    Dissolve,
    FadeToBlack,
}

impl TransitionKind {
    fn filter(self) -> &'static str {
        match self {
            Self::Dissolve => "fade",
            Self::FadeToBlack => "fadeblack",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Music {
    file: String,
    #[serde(default)]
    start: f64,
    #[serde(default = "default_music_gain")]
    gain_db: f64,
    #[serde(default = "default_ducking")]
    duck: bool,
}

fn default_music_gain() -> f64 {
    -18.0
}

fn default_ducking() -> bool {
    true
}

struct Shot {
    frames: u32,
    overlap: u32,
}

impl Plan {
    fn seconds(&self, frames: u32) -> f64 {
        f64::from(frames) / f64::from(self.fps)
    }

    fn timeline(&self) -> Result<Vec<Shot>> {
        if !(16..=1920).contains(&self.width)
            || !(16..=1920).contains(&self.height)
            || self.width * self.height > 1920 * 1080
            || self.width % 2 != 0
            || self.height % 2 != 0
            || !(12..=60).contains(&self.fps)
            || !(0.0..=1.0).contains(&self.fade_seconds)
            || !(0.0..=2.0).contains(&self.edge_fade_seconds)
            || !(1..=MAX_CLIPS).contains(&self.clips.len())
        {
            bail!(
                "Use 1–16 clips, even dimensions up to 1080p, 12–60 fps, shot fades up to one second and edge fades up to two seconds"
            );
        }
        let frame = self.seconds(1);
        let mut incoming = 0;
        let mut source_duration = 0.0;
        let mut shots = Vec::with_capacity(self.clips.len());
        for (index, clip) in self.clips.iter().enumerate() {
            let duration = clip.end - clip.start;
            if !clip.start.is_finite()
                || !clip.end.is_finite()
                || clip.start < 0.0
                || duration < frame
                || !(-60.0..=12.0).contains(&clip.gain_db)
            {
                bail!(
                    "Clip {} needs a valid range of at least one frame and gain between -60 and +12 dB",
                    index + 1
                );
            }
            source_duration += duration;
            if source_duration > 1800.0 {
                bail!("Use no more than 30 minutes of source footage in one edit");
            }
            let frames = (duration * f64::from(self.fps)).round() as u32;
            let overlap = if let Some(transition) = clip.transition {
                if index + 1 == self.clips.len()
                    || !(2.0 * frame..=2.0).contains(&transition.seconds)
                {
                    bail!(
                        "Clip {} needs a following clip and a transition of two frames to two seconds",
                        index + 1
                    );
                }
                (transition.seconds * f64::from(self.fps)).round() as u32
            } else {
                0
            };
            if incoming + overlap >= frames {
                bail!(
                    "Leave at least one frame outside transitions in clip {}",
                    index + 1
                );
            }
            shots.push(Shot { frames, overlap });
            incoming = overlap;
        }
        if let Some(music) = &self.music
            && (!music.start.is_finite()
                || music.start < 0.0
                || !(-60.0..=0.0).contains(&music.gain_db))
        {
            bail!("Music needs a nonnegative start and gain between -60 and 0 dB");
        }
        Ok(shots)
    }
}

pub struct PreparedEdit {
    plan: Plan,
    paths: Vec<PathBuf>,
    music_path: Option<PathBuf>,
    timeline: Vec<Shot>,
    output: PathBuf,
    relative_output: String,
    digest: String,
}

impl PreparedEdit {
    pub fn fingerprint(&self) -> &str {
        &self.digest
    }

    pub fn output(&self) -> &str {
        &self.relative_output
    }
}

pub fn requested(prompt: &str) -> bool {
    let lower = prompt.to_lowercase();
    [
        "video",
        "cinematic",
        "видео",
        "монтаж",
        "кино",
        "vidéo",
        "vídeo",
        ".mp4",
        ".mov",
        ".mkv",
        ".webm",
        "视频",
    ]
    .iter()
    .any(|term| lower.contains(term))
}

pub fn prepare(guard: &WorkspaceGuard, plan_path: &str, output: &str) -> Result<PreparedEdit> {
    use sha2::{Digest, Sha256};
    let (plan_file, _) = guard.open_read_no_follow(plan_path)?;
    let mut bytes = Vec::new();
    plan_file.take(MAX_PLAN + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PLAN {
        bail!("The video plan exceeds 64 KiB");
    }
    let plan: Plan = serde_json::from_slice(&bytes).context("Invalid video plan")?;
    prepare_plan(guard, plan, output, format!("{:x}", Sha256::digest(&bytes)))
}

fn prepare_plan(
    guard: &WorkspaceGuard,
    plan: Plan,
    output: &str,
    digest: String,
) -> Result<PreparedEdit> {
    let timeline = plan.timeline()?;
    let mut paths = Vec::new();
    for clip in &plan.clips {
        let (_, rel) = guard.open_read_no_follow(&clip.file)?;
        paths.push(guard.root().join(rel));
    }
    let music_path = if let Some(music) = &plan.music {
        let (_, rel) = guard.open_read_no_follow(&music.file)?;
        Some(guard.root().join(rel))
    } else {
        None
    };
    let (output, relative_output) = guard.resolve_write_target(output)?;
    if output.extension().and_then(|ext| ext.to_str()) != Some("mp4")
        || output.symlink_metadata().is_ok()
    {
        bail!("Choose a new .mp4 output file");
    }
    let parent = output.parent().context("Missing output directory")?;
    if !parent.is_dir() || parent.canonicalize()? != parent {
        bail!("Choose an existing real directory inside the workspace");
    }
    Ok(PreparedEdit {
        plan,
        paths,
        music_path,
        timeline,
        output,
        relative_output,
        digest,
    })
}

fn inspect_path(path: &Path, formats: &str, cancel: &Cancel) -> Result<Value> {
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        formats,
        "-show_entries",
        "format=duration:stream=index,codec_type,codec_name,width,height,sample_aspect_ratio,avg_frame_rate,nb_frames,channels:stream_side_data=rotation",
        "-of",
        "json",
    ])
    .arg(path);
    let (status, data) =
        process::capture_interruptible(cmd, Duration::from_secs(20), 128 * 1024, || {
            cancel.is_cancelled()
        })
        .context("ffprobe is required to inspect local media")?;
    if !status.success() {
        bail!("Cannot inspect video {}", path.display());
    }
    Ok(serde_json::from_slice(&data)?)
}

pub fn inspect(guard: &WorkspaceGuard, input: &str, cancel: &Cancel) -> Result<Value> {
    let (_, relative) = guard.open_read_no_follow(input)?;
    inspect_path(&guard.root().join(relative), INPUT_FORMATS, cancel)
}

pub fn scenes(guard: &WorkspaceGuard, input: &str, cancel: &Cancel) -> Result<Value> {
    const SCAN_SECONDS: u32 = 600;
    const MAX_CUTS: usize = 100;
    let (_, relative) = guard.open_read_no_follow(input)?;
    let mut command = Command::new("ffmpeg");
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            INPUT_FORMATS,
            "-t",
            &SCAN_SECONDS.to_string(),
            "-i",
        ])
        .arg(guard.root().join(relative))
        .args([
            "-map",
            "0:V:0",
            "-an",
            "-filter_threads",
            "1",
            "-vf",
            "scale=256:144:flags=area,format=yuv420p,setpts=PTS-STARTPTS,scdet=threshold=12:sc_pass=1,metadata=mode=print:key=lavfi.scd.time:file=-",
            "-frames:v",
            &(MAX_CUTS + 1).to_string(),
            "-f",
            "null",
            "-",
        ]);
    let (status, data) =
        process::capture_interruptible(command, Duration::from_secs(120), 32 * 1024, || {
            cancel.is_cancelled()
        })
        .context("FFmpeg is required to detect cuts in local video")?;
    if !status.success() {
        bail!("FFmpeg could not scan video for cuts ({status})");
    }
    let mut cuts: Vec<f64> = std::str::from_utf8(&data)?
        .lines()
        .filter_map(|line| line.strip_prefix("lavfi.scd.time=")?.parse().ok())
        .filter(|time: &f64| time.is_finite() && *time >= 0.0 && *time <= f64::from(SCAN_SECONDS))
        .collect();
    let limit_reached = cuts.len() > MAX_CUTS;
    cuts.truncate(MAX_CUTS);
    Ok(serde_json::json!({
        "cut_seconds": cuts,
        "scan_limit_seconds": SCAN_SECONDS,
        "cut_limit_reached": limit_reached,
    }))
}

fn stream<'a>(info: &'a Value, kind: &str) -> Option<&'a Value> {
    info["streams"]
        .as_array()?
        .iter()
        .find(|entry| entry["codec_type"].as_str() == Some(kind))
}

fn media_duration(info: &Value) -> Option<f64> {
    info["format"]["duration"]
        .as_str()?
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value > 0.0)
}

pub fn cinema(
    guard: &WorkspaceGuard,
    files: &[String],
    music: Option<&str>,
    output: &str,
    cancel: &Cancel,
) -> Result<Value> {
    if !(1..=MAX_CLIPS).contains(&files.len()) {
        bail!("Cinema mode needs 1–16 source clips");
    }
    let mut clips = Vec::with_capacity(files.len());
    for file in files {
        let info = inspect(guard, file, cancel)?;
        let video = stream(&info, "video").with_context(|| format!("No video stream in {file}"))?;
        let end = media_duration(&info).with_context(|| format!("Unknown duration for {file}"))?;
        let (width, height) = (
            video["width"].as_u64().unwrap_or(0),
            video["height"].as_u64().unwrap_or(0),
        );
        let sar = video["sample_aspect_ratio"]
            .as_str()
            .and_then(|ratio| ratio.split_once(':'))
            .and_then(|(num, den)| Some((num.parse::<f64>().ok()?, den.parse::<f64>().ok()?)))
            .filter(|(num, den)| *num > 0.0 && *den > 0.0)
            .map_or(1.0, |(num, den)| num / den);
        let rotated = video["side_data_list"].as_array().is_some_and(|data| {
            data.iter().any(|data| {
                data["rotation"]
                    .as_i64()
                    .is_some_and(|angle| angle % 180 != 0)
            })
        });
        let aspect = (width as f64 * sar) / height.max(1) as f64;
        let aspect = if rotated { aspect.recip() } else { aspect };
        clips.push(Clip {
            file: file.clone(),
            start: 0.0,
            end,
            framing: (aspect < 1.65).then_some(Framing::Fit),
            look: None,
            transition: None,
            gain_db: 0.0,
        });
    }
    let plan = Plan {
        width: 1920,
        height: 804,
        fps: 24,
        fade_seconds: 0.0,
        edge_fade_seconds: 0.35,
        normalize_audio: true,
        framing: Framing::Fill,
        look: Look::Film,
        music: music.map(|file| Music {
            file: file.into(),
            start: 0.0,
            gain_db: default_music_gain(),
            duck: default_ducking(),
        }),
        clips,
    };
    render(prepare_plan(guard, plan, output, String::new())?, cancel)
}

struct StagedOutput(PathBuf);

impl Drop for StagedOutput {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn append_timeline(
    plan: &Plan,
    timeline: &[Shot],
    filters: &mut Vec<String>,
) -> (String, String, u32) {
    let mut length = timeline[0].frames;
    let mut video = "[v0]".to_string();
    let mut audio = "[a0]".to_string();
    for (i, pair) in timeline.windows(2).enumerate() {
        let next = i + 1;
        let overlap = pair[0].overlap;
        if let Some(transition) = plan.clips[i].transition {
            let effect = transition.kind.filter();
            let offset = plan.seconds(length - overlap);
            let duration = plan.seconds(overlap);
            let samples = (duration * 48_000.0).round() as u32;
            filters.push(format!(
                "{video}[v{next}]xfade=transition={effect}:offset={offset:.6}:duration={duration:.6}[vm{next}]"
            ));
            filters.push(format!(
                "{audio}[a{next}]acrossfade=ns={samples}:c1=qsin:c2=qsin[am{next}]"
            ));
        } else {
            filters.push(format!(
                "{video}{audio}[v{next}][a{next}]concat=n=2:v=1:a=1[vm{next}][am{next}]"
            ));
        }
        video = format!("[vt{next}]");
        audio = format!("[am{next}]");
        filters.push(format!("[vm{next}]settb=1/{},setpts=N{video}", plan.fps));
        length += pair[1].frames - overlap;
    }
    (video, audio, length)
}

pub fn render(edit: PreparedEdit, cancel: &Cancel) -> Result<Value> {
    let mut command = Command::new("ffmpeg");
    command.args([
        "-nostdin",
        "-v",
        "error",
        "-y",
        "-filter_complex_threads",
        "2",
    ]);
    let mut filters = Vec::new();
    let Plan {
        width,
        height,
        fps,
        fade_seconds,
        edge_fade_seconds,
        normalize_audio,
        framing,
        look,
        music,
        clips,
    } = &edit.plan;
    let mix_format = if edit.timeline.iter().any(|shot| shot.overlap > 0) {
        "yuv444p"
    } else {
        "yuv420p"
    };
    for (i, ((path, clip), shot)) in edit.paths.iter().zip(clips).zip(&edit.timeline).enumerate() {
        let info = inspect_path(path, INPUT_FORMATS, cancel)?;
        if stream(&info, "video").is_none() {
            bail!("No video stream in {}", clip.file);
        }
        if let Some(duration) = media_duration(&info)
            && clip.end > duration + 0.05
        {
            bail!("Clip ends after media duration in {}", clip.file);
        }
        let source_duration = clip.end - clip.start;
        let duration = edit.plan.seconds(shot.frames);
        command
            .args([
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                INPUT_FORMATS,
                "-ss",
                &format!("{:.6}", clip.start),
                "-t",
                &format!("{source_duration:.6}"),
                "-i",
            ])
            .arg(path);
        let fade = fade_seconds.min(duration / 3.0);
        let stop = duration - fade;
        let video_fade = if fade > 0.0 {
            format!(",fade=t=in:d={fade:.6},fade=t=out:st={stop:.6}:d={fade:.6}")
        } else {
            String::new()
        };
        let audio_fade = if fade > 0.0 {
            format!(",afade=t=in:d={fade:.6},afade=t=out:st={stop:.6}:d={fade:.6}")
        } else {
            String::new()
        };
        let framing =
            clip.framing
                .unwrap_or(*framing)
                .filters(*width, *height, clip.look.unwrap_or(*look));
        let frames = shot.frames;
        filters.push(format!(
            "[{i}:v:0]fps={fps}:start_time=0,{framing},setsar=1,format={mix_format},tpad=stop_mode=clone:stop={frames},trim=end_frame={frames},settb=1/{fps},setpts=N{video_fade}[v{i}]"
        ));
        let audio = if stream(&info, "audio").is_some() {
            format!(
                "[{i}:a:0]aresample=48000:async=1:first_pts=0,aformat=channel_layouts=stereo,apad"
            )
        } else {
            "anullsrc=r=48000:cl=stereo".into()
        };
        let gain = clip.gain_db;
        filters.push(format!(
            "{audio},atrim=duration={duration:.6},asetpts=N/SR/TB,volume={gain:.2}dB{audio_fade}[a{i}]"
        ));
    }
    let (video, mut audio, total_frames) =
        append_timeline(&edit.plan, &edit.timeline, &mut filters);
    let total_duration = edit.plan.seconds(total_frames);
    let edge = edge_fade_seconds.min(total_duration / 3.0);
    let edge_start = total_duration - edge;
    let edge_frames = ((edge * f64::from(*fps)).round() as u32).min((total_frames - 1) / 2);
    let video_edges = if edge_frames > 0 {
        let fade_out = total_frames - 1 - edge_frames;
        format!(",fade=t=in:n={edge_frames},fade=t=out:s={fade_out}:n={edge_frames}")
    } else {
        String::new()
    };
    filters.push(format!("{video}format=yuv420p{video_edges}[v]"));
    if let Some((music, path)) = music.as_ref().zip(edit.music_path.as_deref()) {
        let info = inspect_path(path, AUDIO_FORMATS, cancel)?;
        if stream(&info, "audio").is_none()
            || media_duration(&info).is_some_and(|duration| music.start >= duration)
        {
            bail!("No usable audio at the music start time in {}", music.file);
        }
        let index = clips.len();
        command
            .args([
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                AUDIO_FORMATS,
                "-ss",
                &format!("{:.6}", music.start),
                "-t",
                &format!("{total_duration:.6}"),
                "-i",
            ])
            .arg(path);
        let played = media_duration(&info).map_or(total_duration, |duration| {
            total_duration.min(duration - music.start)
        });
        let ramp = (played / 3.0).min(0.7);
        let ramp_start = played - ramp;
        let gain = music.gain_db;
        filters.push(format!(
            "[{index}:a:0]aresample=48000,aformat=channel_layouts=stereo,apad,atrim=duration={total_duration:.6},asetpts=N/SR/TB,volume={gain:.2}dB,afade=t=in:d={ramp:.6},afade=t=out:st={ramp_start:.6}:d={ramp:.6}[music]"
        ));
        let (program, backing) = if music.duck {
            filters.push(format!("{audio}asplit[program][key]"));
            filters.push("[music][key]sidechaincompress=threshold=0.035:ratio=4:attack=20:release=280[backing]".into());
            ("[program]", "[backing]")
        } else {
            (audio.as_str(), "[music]")
        };
        filters.push(format!(
            "{program}{backing}amix=inputs=2:duration=first:normalize=0[mix]"
        ));
        audio = "[mix]".into();
    }
    let audio_edges = if edge > 0.0 {
        format!(",afade=t=in:d={edge:.6},afade=t=out:st={edge_start:.6}:d={edge:.6}")
    } else {
        String::new()
    };
    let mastering = if *normalize_audio {
        ",loudnorm=I=-16:LRA=11:TP=-1.5,aresample=48000"
    } else if music.is_some() || clips.iter().any(|clip| clip.gain_db > 0.0) {
        ",alimiter=limit=0.8414:level=0:latency=1"
    } else {
        ""
    };
    filters.push(format!(
        "{audio}apad,atrim=duration={total_duration:.6}{audio_edges}{mastering}[a]"
    ));
    let temp_path = edit
        .output
        .with_file_name(format!(".kaic-video-{}.mp4", uuid::Uuid::new_v4()));
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp_path)?;
    let staged = StagedOutput(temp_path);
    command
        .args([
            "-filter_complex",
            &filters.join(";"),
            "-map",
            "[v]",
            "-map",
            "[a]",
            "-c:v",
            "libx264",
            "-threads",
            "4",
            "-preset",
            "medium",
            "-crf",
            "18",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-movflags",
            "+faststart",
        ])
        .arg(&staged.0);
    let (status, _) =
        process::capture_interruptible(command, Duration::from_secs(1800), 16 * 1024, || {
            cancel.is_cancelled()
        })
        .context("FFmpeg with libx264 and AAC is required")?;
    if !status.success() {
        bail!("FFmpeg could not render the edit ({status})");
    }
    let result = inspect_path(&staged.0, INPUT_FORMATS, cancel)?;
    let video_matches = stream(&result, "video").is_some_and(|entry| {
        entry["width"] == *width
            && entry["height"] == *height
            && entry["nb_frames"]
                .as_str()
                .and_then(|count| count.parse().ok())
                == Some(total_frames)
    });
    if !video_matches
        || stream(&result, "audio").is_none()
        || media_duration(&result).is_none_or(|rendered| (rendered - total_duration).abs() > 0.10)
    {
        bail!("The output failed its video, audio or duration check");
    }
    fs::File::open(&staged.0)?.sync_all()?;
    if cancel.is_cancelled() {
        bail!("The video render was cancelled");
    }
    fs::hard_link(&staged.0, &edit.output)
        .context("Could not publish output. Existing files are kept.")?;
    Ok(serde_json::json!({"output": edit.relative_output, "media": result}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plan(clips: Value) -> Plan {
        serde_json::from_value(json!({"width": 320, "height": 134, "fps": 24, "clips": clips}))
            .unwrap()
    }

    #[test]
    fn mixed_cuts_and_overlaps_use_the_assembled_timeline() {
        let plan = plan(json!([
            {"file": "a.mp4", "start": 0, "end": 2,
             "transition": {"kind": "dissolve", "seconds": 0.5}},
            {"file": "b.mp4", "start": 0, "end": 2},
            {"file": "c.mp4", "start": 0, "end": 2,
             "transition": {"kind": "fade_to_black", "seconds": 1}},
            {"file": "d.mp4", "start": 0, "end": 3}
        ]));
        let mut filters = Vec::new();
        let (_, _, frames) = append_timeline(&plan, &plan.timeline().unwrap(), &mut filters);
        assert_eq!(frames, 180);
        let graph = filters.join(";");
        assert!(graph.contains("xfade=transition=fade:offset=1.500000:duration=0.500000"));
        assert!(graph.contains("concat=n=2:v=1:a=1"));
        assert!(graph.contains("xfade=transition=fadeblack:offset=4.500000:duration=1.000000"));
        assert!(graph.contains("acrossfade=ns=48000"));
    }

    #[test]
    fn invalid_transition_cannot_consume_a_shot_or_follow_the_last_shot() {
        let clips = json!([
            {"file": "a.mp4", "start": 0, "end": 2,
             "transition": {"kind": "dissolve", "seconds": 0.5}},
            {"file": "b.mp4", "start": 0, "end": 1,
             "transition": {"kind": "dissolve", "seconds": 0.5}},
            {"file": "c.mp4", "start": 0, "end": 2}
        ]);
        assert!(plan(clips).timeline().is_err());
        let clips = json!([
            {"file": "a.mp4", "start": 0, "end": 2,
             "transition": {"kind": "dissolve", "seconds": 0.5}}
        ]);
        assert!(plan(clips).timeline().is_err());
    }
}
