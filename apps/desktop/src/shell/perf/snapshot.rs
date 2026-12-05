//! Immutable published snapshot DTOs matching `contract.json` 1.16 (`PerfSnapshot`) and direct
//! Psychoscript `Val` serialization with zero intermediate JSON strings.

use std::time::Duration;

use opencode_plugin_runtime::js::{HostCtx, Val};
use rune::FrameStage;
use rune::time::Instant;
use rune_perf_monitor::{
    Activity, BinRange, BudgetVerdict, CacheCounts, Capture, FrameSample, Quantile, StageGroup,
    StageTimes, WindowSnapshot,
};

#[derive(Clone, Debug)]
pub struct PerfBin {
    pub lower_ms: f64,
    pub upper_exclusive_ms: Option<f64>,
}

impl From<BinRange> for PerfBin {
    fn from(r: BinRange) -> Self {
        Self {
            lower_ms: dur_ms(r.lower),
            upper_exclusive_ms: r.upper_exclusive.map(dur_ms),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerdictKind {
    Warming,
    Calm,
    Breach,
}

impl VerdictKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warming => "warming",
            Self::Calm => "calm",
            Self::Breach => "breach",
        }
    }
}

#[derive(Clone, Debug)]
pub struct PerfLatency {
    pub count: usize,
    pub minimum_samples: u16,
    pub budget_ms: f64,
    pub breaches: usize,
    pub verdict: VerdictKind,
    pub p50: Option<PerfBin>,
    pub p95: Option<PerfBin>,
    pub p99: Option<PerfBin>,
    pub p995: Option<PerfBin>,
    pub mean_ms: Option<f64>,
    pub max_ms: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PerfActivity {
    Unknown,
    Rest,
    Idle,
    Active { drawn_hz: f64 },
    PhantomWake { unchanged_hz: f64 },
}

impl From<Activity> for PerfActivity {
    fn from(a: Activity) -> Self {
        match a {
            Activity::Unknown => Self::Unknown,
            Activity::Rest => Self::Rest,
            Activity::Idle => Self::Idle,
            Activity::Active { drawn_hz } => Self::Active { drawn_hz },
            Activity::PhantomWake { unchanged_hz } => Self::PhantomWake { unchanged_hz },
        }
    }
}

#[derive(Clone, Debug)]
pub struct PerfStages {
    pub exclusive_ms: Vec<(&'static str, f64)>,
    pub group_ms: Vec<(&'static str, f64)>,
    pub largest_work_stage: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PerfCacheCounts {
    pub hits: u64,
    pub misses: u64,
    pub hit_rate: Option<f64>,
}

impl From<CacheCounts> for PerfCacheCounts {
    fn from(c: CacheCounts) -> Self {
        Self { hits: c.hits, misses: c.misses, hit_rate: c.hit_rate() }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PerfCaches {
    pub memo: PerfCacheCounts,
    pub paint: PerfCacheCounts,
    pub app: PerfCacheCounts,
}

#[derive(Clone, Debug)]
pub struct PerfPoint {
    pub seq: String,
    pub at_ms: f64,
    pub work_ms: Option<f64>,
    pub input_to_frame_ms: Option<f64>,
    pub ui_alloc_bytes: Option<u64>,
    pub ui_alloc_requests: Option<u64>,
    pub rolling_p995: Option<PerfBin>,
    pub group_ms: Option<Vec<(&'static str, f64)>>,
}

#[derive(Clone, Debug)]
pub struct PerfFrameDetail {
    pub point: PerfPoint,
    pub stages: Option<PerfStages>,
}

#[derive(Clone, Debug)]
pub struct PerfWindow {
    pub revision: u64,
    pub observed: bool,
    pub capture: Capture,
    pub activity: PerfActivity,
    pub latency: PerfLatency,
    pub frames: Vec<PerfPoint>,
    pub recent_breaches: Vec<PerfFrameDetail>,
    pub worst: Option<PerfFrameDetail>,
    pub held_peak: Option<PerfFrameDetail>,
    pub mean_stages: Option<PerfStages>,
    pub eligible_stage_frames: usize,
    pub dominant_breach_stage: Option<&'static str>,
    pub caches: PerfCaches,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessStatus {
    Waiting,
    Available,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    Unsupported,
}

impl ProcessStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Available => "available",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Clone, Debug)]
pub struct PerfMemoryPoint {
    pub at_ms: f64,
    pub resident_bytes: Option<u64>,
    pub resident_peak_bytes: Option<u64>,
    pub private_commit_bytes: Option<u64>,
    pub anonymous_resident_bytes: Option<u64>,
    pub footprint_bytes: Option<u64>,
    pub footprint_peak_bytes: Option<u64>,
    pub heap_live_bytes: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct PerfProcess {
    pub revision: u64,
    pub status: ProcessStatus,
    pub samples: Vec<PerfMemoryPoint>,
    pub rss_bytes_per_second: Option<f64>,
    pub last_rest_rss_drop_bytes: Option<i64>,
}

impl PerfProcess {
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn unsupported() -> Self {
        Self {
            revision: 0,
            status: ProcessStatus::Unsupported,
            samples: Vec::new(),
            rss_bytes_per_second: None,
            last_rest_rss_drop_bytes: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PerfSnapshot {
    pub window: PerfWindow,
    pub process: PerfProcess,
}

#[inline]
pub fn dur_ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

pub fn capture_str(c: Capture) -> &'static str {
    match c {
        Capture::Live => "live",
        Capture::ArmedTrigger => "armed",
        Capture::Frozen => "frozen",
    }
}

pub fn stage_name(s: FrameStage) -> &'static str {
    match s {
        FrameStage::Redraw => "redraw",
        FrameStage::DisplayLink => "displayLink",
        FrameStage::Acquire => "acquire",
        FrameStage::Runtime => "runtime",
        FrameStage::View => "view",
        FrameStage::Commit => "commit",
        FrameStage::Layout => "layout",
        FrameStage::Text => "text",
        FrameStage::GlyphAtlas => "glyphAtlas",
        FrameStage::Paint => "paint",
        FrameStage::Apply => "apply",
        FrameStage::Upload => "upload",
        FrameStage::Encode => "encode",
        FrameStage::Submit => "submit",
        FrameStage::Present => "present",
        FrameStage::TextWarm => "textWarm",
        FrameStage::SystemFontFallback => "systemFontFallback",
        _ => "other",
    }
}

const ALL_GROUPS: [(StageGroup, &str); 8] = [
    (StageGroup::Host, "host"),
    (StageGroup::View, "view"),
    (StageGroup::Layout, "layout"),
    (StageGroup::Text, "text"),
    (StageGroup::Paint, "paint"),
    (StageGroup::EncodeSubmit, "encodeSubmit"),
    (StageGroup::Pacing, "pacing"),
    (StageGroup::Other, "other"),
];

pub fn project_groups(times: &StageTimes) -> Vec<(&'static str, f64)> {
    let mut out = Vec::with_capacity(8);
    for (group, name) in ALL_GROUPS {
        let d = times.group(group);
        if !d.is_zero() {
            out.push((name, dur_ms(d)));
        }
    }
    out
}

pub fn project_stages(times: &StageTimes) -> PerfStages {
    let mut exclusive_ms: Vec<(&'static str, f64)> = times
        .iter()
        .map(|(stage, dur)| (stage_name(stage), dur_ms(dur)))
        .collect();
    if !times.other().is_zero() {
        exclusive_ms.push(("other", dur_ms(times.other())));
    }
    PerfStages {
        exclusive_ms,
        group_ms: project_groups(times),
        largest_work_stage: times.largest_non_pacing_stage().map(stage_name),
    }
}

fn project_point(s: &FrameSample, origin: Instant) -> PerfPoint {
    PerfPoint {
        seq: s.seq.to_string(),
        at_ms: s.at.saturating_duration_since(origin).as_secs_f64() * 1000.0,
        work_ms: s.work.map(dur_ms),
        input_to_frame_ms: s.input_to_frame.map(dur_ms),
        ui_alloc_bytes: s.ui_alloc.map(|a| a.bytes),
        ui_alloc_requests: s.ui_alloc.map(|a| a.requests),
        rolling_p995: s.rolling_p995.map(PerfBin::from),
        group_ms: s.stages.as_ref().map(project_groups),
    }
}

fn project_detail(s: &FrameSample, origin: Instant) -> PerfFrameDetail {
    PerfFrameDetail {
        point: project_point(s, origin),
        stages: s.stages.as_ref().map(project_stages),
    }
}

/// Projects a borrowed upstream [`WindowSnapshot`] into an immutable [`PerfWindow`] without
/// duplicating any histogram, quantile, stage-unwind, or cache reducer logic.
pub fn project_window(
    snap: &WindowSnapshot<'_>,
    revision: u64,
    observed: bool,
    minimum_samples: u16,
    origin: Instant,
) -> PerfWindow {
    let hist = snap.latency();
    let verdict = match snap.verdict() {
        BudgetVerdict::Warming { .. } => VerdictKind::Warming,
        BudgetVerdict::Calm => VerdictKind::Calm,
        BudgetVerdict::Breach => VerdictKind::Breach,
    };
    let latency = PerfLatency {
        count: hist.len(),
        minimum_samples,
        budget_ms: dur_ms(hist.budget()),
        breaches: hist.breaches(),
        verdict,
        p50: hist.quantile(Quantile::P50).map(PerfBin::from),
        p95: hist.quantile(Quantile::P95).map(PerfBin::from),
        p99: hist.quantile(Quantile::P99).map(PerfBin::from),
        p995: hist.quantile(Quantile::P995).map(PerfBin::from),
        mean_ms: hist.mean().map(dur_ms),
        max_ms: hist.max().map(dur_ms),
    };
    let cs = snap.cache_summary();
    let caches = PerfCaches {
        memo: cs.memo.into(),
        paint: cs.paint.into(),
        app: snap.app_cache(0).into(),
    };
    PerfWindow {
        revision,
        observed,
        capture: snap.capture(),
        activity: snap.activity().into(),
        latency,
        frames: snap.frames().map(|s| project_point(s, origin)).collect(),
        recent_breaches: snap.recent_breaches().map(|s| project_detail(s, origin)).collect(),
        worst: snap.worst().map(|s| project_detail(s, origin)),
        held_peak: snap.held_peak().map(|s| project_detail(s, origin)),
        mean_stages: snap.mean_stages().as_ref().map(project_stages),
        eligible_stage_frames: snap.eligible_stage_frames(),
        dominant_breach_stage: snap.dominant_breach_stage().map(stage_name),
        caches,
    }
}

// ---- Direct Psychoscript `Val` marshaling (no intermediate JSON) ------------------------------

fn opt_num(v: Option<f64>) -> Val {
    v.filter(|n| n.is_finite()).map_or(Val::NULL, Val::num)
}

fn opt_u64(v: Option<u64>) -> Val {
    v.map_or(Val::NULL, |n| Val::num(n as f64))
}

fn opt_i64(v: Option<i64>) -> Val {
    v.map_or(Val::NULL, |n| Val::num(n as f64))
}

fn bin_val(ctx: &mut HostCtx<'_>, bin: Option<&PerfBin>) -> Val {
    let Some(b) = bin else { return Val::NULL };
    let o = ctx.new_object(2);
    ctx.obj_set_str(o, "lowerMs", Val::num(b.lower_ms));
    ctx.obj_set_str(o, "upperExclusiveMs", opt_num(b.upper_exclusive_ms));
    o
}

fn map_val(ctx: &mut HostCtx<'_>, pairs: &[(&'static str, f64)]) -> Val {
    let o = ctx.new_object(pairs.len());
    for &(k, v) in pairs {
        ctx.obj_set_str(o, k, Val::num(v));
    }
    o
}

fn stages_val(ctx: &mut HostCtx<'_>, stages: Option<&PerfStages>) -> Val {
    let Some(st) = stages else { return Val::NULL };
    let o = ctx.new_object(3);
    let exc = map_val(ctx, &st.exclusive_ms);
    let grp = map_val(ctx, &st.group_ms);
    let largest = st.largest_work_stage.map_or(Val::NULL, |s| ctx.new_str(s));
    ctx.obj_set_str(o, "exclusiveMs", exc);
    ctx.obj_set_str(o, "groupMs", grp);
    ctx.obj_set_str(o, "largestWorkStage", largest);
    o
}

fn cache_val(ctx: &mut HostCtx<'_>, c: PerfCacheCounts) -> Val {
    let o = ctx.new_object(3);
    ctx.obj_set_str(o, "hits", Val::num(c.hits as f64));
    ctx.obj_set_str(o, "misses", Val::num(c.misses as f64));
    ctx.obj_set_str(o, "hitRate", opt_num(c.hit_rate));
    o
}

fn point_fields(ctx: &mut HostCtx<'_>, o: Val, pt: &PerfPoint) {
    let seq = ctx.new_str(&pt.seq);
    let p995 = bin_val(ctx, pt.rolling_p995.as_ref());
    let grp = pt.group_ms.as_deref().map_or(Val::NULL, |g| map_val(ctx, g));
    ctx.obj_set_str(o, "seq", seq);
    ctx.obj_set_str(o, "atMs", Val::num(pt.at_ms));
    ctx.obj_set_str(o, "workMs", opt_num(pt.work_ms));
    ctx.obj_set_str(o, "inputToFrameMs", opt_num(pt.input_to_frame_ms));
    ctx.obj_set_str(o, "uiAllocBytes", opt_u64(pt.ui_alloc_bytes));
    ctx.obj_set_str(o, "uiAllocRequests", opt_u64(pt.ui_alloc_requests));
    ctx.obj_set_str(o, "rollingP995", p995);
    ctx.obj_set_str(o, "groupMs", grp);
}

fn detail_val(ctx: &mut HostCtx<'_>, detail: Option<&PerfFrameDetail>) -> Val {
    let Some(d) = detail else { return Val::NULL };
    let o = ctx.new_object(9);
    point_fields(ctx, o, &d.point);
    let st = stages_val(ctx, d.stages.as_ref());
    ctx.obj_set_str(o, "stages", st);
    o
}

/// Serializes an immutable [`PerfSnapshot`] directly into a Psychoscript JS object.
pub fn to_js_val(ctx: &mut HostCtx<'_>, snap: &PerfSnapshot) -> Val {
    let w = &snap.window;
    let act = ctx.new_object(3);
    let (kind, drawn_hz, unchanged_hz) = match w.activity {
        PerfActivity::Unknown => ("unknown", None, None),
        PerfActivity::Rest => ("rest", None, None),
        PerfActivity::Idle => ("idle", None, None),
        PerfActivity::Active { drawn_hz } => ("active", Some(drawn_hz), None),
        PerfActivity::PhantomWake { unchanged_hz } => ("phantomWake", None, Some(unchanged_hz)),
    };
    let kind_s = ctx.new_str(kind);
    ctx.obj_set_str(act, "kind", kind_s);
    ctx.obj_set_str(act, "drawnHz", opt_num(drawn_hz));
    ctx.obj_set_str(act, "unchangedHz", opt_num(unchanged_hz));

    let lat = ctx.new_object(11);
    let verdict_s = ctx.new_str(w.latency.verdict.as_str());
    let p50 = bin_val(ctx, w.latency.p50.as_ref());
    let p95 = bin_val(ctx, w.latency.p95.as_ref());
    let p99 = bin_val(ctx, w.latency.p99.as_ref());
    let p995 = bin_val(ctx, w.latency.p995.as_ref());
    ctx.obj_set_str(lat, "count", Val::num(w.latency.count as f64));
    ctx.obj_set_str(lat, "minimumSamples", Val::num(f64::from(w.latency.minimum_samples)));
    ctx.obj_set_str(lat, "budgetMs", Val::num(w.latency.budget_ms));
    ctx.obj_set_str(lat, "breaches", Val::num(w.latency.breaches as f64));
    ctx.obj_set_str(lat, "verdict", verdict_s);
    ctx.obj_set_str(lat, "p50", p50);
    ctx.obj_set_str(lat, "p95", p95);
    ctx.obj_set_str(lat, "p99", p99);
    ctx.obj_set_str(lat, "p995", p995);
    ctx.obj_set_str(lat, "meanMs", opt_num(w.latency.mean_ms));
    ctx.obj_set_str(lat, "maxMs", opt_num(w.latency.max_ms));

    let frame_vals: Vec<Val> = w
        .frames
        .iter()
        .map(|pt| {
            let o = ctx.new_object(8);
            point_fields(ctx, o, pt);
            o
        })
        .collect();
    let frames_arr = ctx.new_array_from(&frame_vals);

    let breach_vals: Vec<Val> = w.recent_breaches.iter().map(|d| detail_val(ctx, Some(d))).collect();
    let breaches_arr = ctx.new_array_from(&breach_vals);

    let caches = ctx.new_object(3);
    let cmemo = cache_val(ctx, w.caches.memo);
    let cpaint = cache_val(ctx, w.caches.paint);
    let capp = cache_val(ctx, w.caches.app);
    ctx.obj_set_str(caches, "memo", cmemo);
    ctx.obj_set_str(caches, "paint", cpaint);
    ctx.obj_set_str(caches, "app", capp);

    let win = ctx.new_object(13);
    let cap_s = ctx.new_str(capture_str(w.capture));
    let worst = detail_val(ctx, w.worst.as_ref());
    let held = detail_val(ctx, w.held_peak.as_ref());
    let mean_st = stages_val(ctx, w.mean_stages.as_ref());
    let dom = w.dominant_breach_stage.map_or(Val::NULL, |s| ctx.new_str(s));
    ctx.obj_set_str(win, "revision", Val::num(w.revision as f64));
    ctx.obj_set_str(win, "observed", Val::bool(w.observed));
    ctx.obj_set_str(win, "capture", cap_s);
    ctx.obj_set_str(win, "activity", act);
    ctx.obj_set_str(win, "latency", lat);
    ctx.obj_set_str(win, "frames", frames_arr);
    ctx.obj_set_str(win, "recentBreaches", breaches_arr);
    ctx.obj_set_str(win, "worst", worst);
    ctx.obj_set_str(win, "heldPeak", held);
    ctx.obj_set_str(win, "meanStages", mean_st);
    ctx.obj_set_str(win, "eligibleStageFrames", Val::num(w.eligible_stage_frames as f64));
    ctx.obj_set_str(win, "dominantBreachStage", dom);
    ctx.obj_set_str(win, "caches", caches);

    let p = &snap.process;
    let mem_vals: Vec<Val> = p
        .samples
        .iter()
        .map(|m| {
            let o = ctx.new_object(8);
            ctx.obj_set_str(o, "atMs", Val::num(m.at_ms));
            ctx.obj_set_str(o, "residentBytes", opt_u64(m.resident_bytes));
            ctx.obj_set_str(o, "residentPeakBytes", opt_u64(m.resident_peak_bytes));
            ctx.obj_set_str(o, "privateCommitBytes", opt_u64(m.private_commit_bytes));
            ctx.obj_set_str(o, "anonymousResidentBytes", opt_u64(m.anonymous_resident_bytes));
            ctx.obj_set_str(o, "footprintBytes", opt_u64(m.footprint_bytes));
            ctx.obj_set_str(o, "footprintPeakBytes", opt_u64(m.footprint_peak_bytes));
            ctx.obj_set_str(o, "heapLiveBytes", opt_i64(m.heap_live_bytes));
            o
        })
        .collect();
    let mem_arr = ctx.new_array_from(&mem_vals);
    let proc_obj = ctx.new_object(5);
    let status_s = ctx.new_str(p.status.as_str());
    ctx.obj_set_str(proc_obj, "revision", Val::num(p.revision as f64));
    ctx.obj_set_str(proc_obj, "status", status_s);
    ctx.obj_set_str(proc_obj, "samples", mem_arr);
    ctx.obj_set_str(proc_obj, "rssBytesPerSecond", opt_num(p.rss_bytes_per_second));
    ctx.obj_set_str(proc_obj, "lastRestRssDropBytes", opt_i64(p.last_rest_rss_drop_bytes));

    let root = ctx.new_object(2);
    ctx.obj_set_str(root, "window", win);
    ctx.obj_set_str(root, "process", proc_obj);
    root
}