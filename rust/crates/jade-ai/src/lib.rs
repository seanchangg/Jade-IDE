//! Jade AI inline-completion backend — Rust port of
//! `src/main/inline-completion.ts` (the Electron main-process class
//! `InlineCompletionBackend`).
//!
//! The backend speaks llama.cpp's HTTP `/infill` (fill-in-the-middle) + `/health`
//! API. It resolves an endpoint in three steps and, failing that, spawns and
//! supervises its own `llama-server` child process (TS :7-13):
//!   1. `JADE_FIM_ENDPOINT` env var (user-managed server, any host)
//!   2. `http://127.0.0.1:8012` (llama.vscode convention — adopt if running)
//!   3. `http://127.0.0.1:8630` (our managed port — adopts a crashed run's orphan)
//!   4. spawn our own `llama-server` over the tier's local FIM GGUF (or GGUFs)
//!
//! See `docs/jade-feature-inventory.md` §8.7 for the preserved contract. This is
//! a "thin client" identity feature: any server honoring `/health` +
//! `/infill {content}` can replace the managed one via `JADE_FIM_ENDPOINT`.
//!
//! No GUI dependencies: status is published over a [`tokio::sync::watch`] channel
//! (the analogue of the TS `onStatus` listener list, TS :113-115) for Phase-3
//! wiring to consume.

mod backend;
pub mod chat;
pub mod presets;

pub use backend::InlineCompletionBackend;
pub use chat::{
    ApiKey, ChatBackend, ChatDelta, ChatError, ChatModel, ChatProviderId, ChatRequest, Effort,
    KeySource, Lane, LocalStatus, StopReason,
};
pub use presets::ChatTier;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Managed-model tiers: the two from-scratch 100M models trained in `ml/`,
/// and `Auto`, which picks one of them for each request by the file type.
/// Both models are GGUFs that llama.cpp serves off disk, so a tier works only
/// on a machine that has its file.
///
/// These replace the Qwen2.5-Coder tiers of the old `AI_MODELS` (TS :19-23,
/// shared/types.ts :281). A saved `~/.config/jade/ai.json` that names one of
/// those tiers loads as `Auto` (see the aliases).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiModelId {
    /// The default. The model for each request comes from the file name:
    /// pixie-100m for Python, sprite-100m for every other file. See
    /// [`AiModelId::route`] for the rules.
    ///
    /// One server serves both, as router presets (see [`presets`]). The
    /// router loads a preset when a request first asks for it, so a session
    /// that opens only Python files never loads sprite-100m.
    ///
    /// The aliases are the names of the removed Qwen2.5-Coder tiers. An
    /// `ai.json` with one of them must load, and not drop every saved AI
    /// setting to the defaults with a parse error.
    #[default]
    #[serde(alias = "fastest", alias = "fast", alias = "balanced", alias = "best")]
    Auto,
    /// sprite-100m — the from-scratch 100M model trained in `ml/` on C++ and
    /// Metal. `Auto` gives it every file that is not Python. See
    /// [`sprite_model_path`].
    ///
    /// The alias keeps a saved `~/.config/jade/ai.json` that still says
    /// `"ghost"` working; the model carried that name until 2026-08-09.
    #[serde(alias = "ghost")]
    Sprite,
    /// pixie-100m — the Python sibling of sprite-100m: the same architecture,
    /// trained on Python with an AI/ML focus. See [`pixie_model_path`].
    Pixie,
}

/// The FIM preset of each model `Auto` can serve, in preset-file order.
///
/// [`AiModelId::fim_presets`] (what the preset file holds) and
/// [`AiModelId::route`] (what a request asks for) both read this table, and
/// `route` only picks from what `fim_presets` returns. Thus a request can
/// only name a section that the file holds.
const AUTO_PRESETS: [(&str, AiModelId); 2] = [
    (presets::FIM_PIXIE_MODEL, AiModelId::Pixie),
    (presets::FIM_SPRITE_MODEL, AiModelId::Sprite),
];

/// The file extensions `Auto` gives to pixie-100m (lowercase, no dot). Every
/// other file goes to sprite-100m.
const PYTHON_EXTENSIONS: [&str; 3] = ["py", "pyi", "pyw"];

/// The GGUF the `Sprite` tier serves. `$JADE_SPRITE_MODEL` overrides it, so a
/// fresh export can be tried without rebuilding the app.
///
/// `sprite-100m-v2-mw` (2026-08-08): the v2 from-scratch run plus a
/// middle-loss-weight anneal. 41.3% Perfect Lines at Q8_0 on metalLLM, against
/// 17% for the model it replaced. Name the file explicitly rather than a moving
/// "final" alias, so the shipped model is readable from the source.
///
/// The runs in `ml/train/runs/` keep their original `ghost-*` names. Those are
/// the record the logs and `HANDOFF.md` refer to, so renaming them would break
/// the trail; only the shipped model took the new name.
pub fn sprite_model_path() -> PathBuf {
    match std::env::var("JADE_SPRITE_MODEL") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(std::env::var("HOME").unwrap_or_default())
            .join("models/sprite-100m/sprite-100m-v2-mw-q8_0.gguf"),
    }
}

/// The GGUF the `Pixie` tier serves. `$JADE_PIXIE_MODEL` overrides it, as
/// `$JADE_SPRITE_MODEL` does for sprite.
///
/// `pixie-100m-mw0.02` (trained 2026-12-07): the base run plus an anneal with
/// a middle-loss weight of 0.02. 38.1% Perfect Lines on held-out Python on
/// the training box. On this laptop, through llama-server at `-b 1706`, it
/// gets 34.1% at 158-243 ms for each request, against 35.2% at 341-362 ms for
/// Qwen2.5-Coder 0.5B on the same cases: equal inside the noise, and 1.5 to
/// 2.2 times faster. See `ml/PIXIE.md`.
pub fn pixie_model_path() -> PathBuf {
    match std::env::var("JADE_PIXIE_MODEL") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(std::env::var("HOME").unwrap_or_default())
            .join("models/pixie-100m/pixie-100m-mw0.02-q8_0.gguf"),
    }
}

impl AiModelId {
    /// The GGUF this tier serves. `Auto` has no one model; it answers with
    /// sprite-100m's file, its model for every file that is not Python, for
    /// a caller that needs one. The preset file and the routing never ask
    /// `Auto` for a path: they use [`fim_presets`](Self::fim_presets).
    pub fn model_path(self) -> PathBuf {
        match self {
            AiModelId::Sprite | AiModelId::Auto => sprite_model_path(),
            AiModelId::Pixie => pixie_model_path(),
        }
    }

    /// The FIM sections the preset file holds for this tier, as
    /// (preset id, model tier) pairs, in file order.
    ///
    /// A tier the user chose by name has one section, [`presets::FIM_MODEL`],
    /// whether or not its GGUF exists (the backend refuses to start without
    /// it). `Auto` has a section for each model whose GGUF is on disk:
    /// [`presets::FIM_PIXIE_MODEL`], then [`presets::FIM_SPRITE_MODEL`]. It is
    /// empty when neither file exists, and the backend then refuses to start.
    pub fn fim_presets(self) -> Vec<(&'static str, AiModelId)> {
        if self != AiModelId::Auto {
            return vec![(presets::FIM_MODEL, self)];
        }
        AUTO_PRESETS
            .into_iter()
            .filter(|(_, tier)| tier.model_path().exists())
            .collect()
    }

    /// The preset that a request for `filename` names in its `model` field.
    ///
    /// A tier the user chose by name always names [`presets::FIM_MODEL`].
    /// `Auto` reads the extension of `filename` (case-insensitive):
    ///
    /// | file | wanted model | preset |
    /// |---|---|---|
    /// | `.py`, `.pyi`, `.pyw` | pixie-100m | [`presets::FIM_PIXIE_MODEL`] |
    /// | any other file, or no file name | sprite-100m | [`presets::FIM_SPRITE_MODEL`] |
    ///
    /// `Auto` picks only from [`fim_presets`](Self::fim_presets): when the
    /// wanted model's GGUF does not exist, the request goes to the model that
    /// does exist. When neither exists, it names [`presets::FIM_MODEL`], the
    /// one section of a preset file from a Jade before `Auto`, which is the
    /// only server `Auto` can then be connected to.
    ///
    /// The check runs for each request (a `stat` for each GGUF), so a GGUF
    /// that appears after the server started can produce a request for a
    /// section that the running server does not have. The backend then
    /// retries on [`presets::FIM_MODEL`], and a restart of the server adds
    /// the section.
    pub fn route(self, filename: Option<&str>) -> &'static str {
        let sections = self.fim_presets();
        let python = filename
            .and_then(|f| Path::new(f).extension())
            .and_then(|e| e.to_str())
            .is_some_and(|e| PYTHON_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
        let wanted = if python {
            AiModelId::Pixie
        } else {
            AiModelId::Sprite
        };
        // A named tier holds one section, `FIM_MODEL`, so it falls through
        // to `first()` for every file whose model it is not.
        sections
            .iter()
            .find(|(_, tier)| *tier == wanted)
            .or(sections.first())
            .map_or(presets::FIM_MODEL, |&(id, _)| id)
    }

    /// `-b` / `-ub` for this model. llama-server derives how much prefix
    /// `/infill` keeps from the batch size — `n_prefix_take = 3*(n_batch/4)`
    /// — so this is a quality knob, not only a throughput one.
    ///
    /// sprite-100m trains on prefixes up to 1280 tokens; 1024 would feed it
    /// only 768. Measured on metalLLM, 400 cases, two independent case
    /// samples: 17.0%/13.2% Perfect Lines at `-b 1024` against 21.2%/21.8%
    /// at 1792. CAUTION — that curve is NOT monotonic (1408 scores below
    /// 1024, and 1920 collapses to ~9%), so 1792 is the best measured point,
    /// not an understood optimum. See `ml/HANDOFF.md`.
    ///
    /// pixie-100m trains with the same clamp (prefix 1280 + suffix 448
    /// tokens), and 1706 is that clamp. Its curve is almost flat: 37.05%
    /// Perfect Lines at `-b 1024`, 38.30% at 1706, 37.65% at 1792, and 36.25%
    /// at 1920 (`ml/PIXIE.md`). 1706 is the peak. `-b 1024` would cost 1.25
    /// points and make a request faster: a p50 of about 100 ms against
    /// 158-243 ms on this laptop.
    ///
    /// `Auto` answers with sprite-100m's value, as for
    /// [`model_path`](Self::model_path). The preset file gives each of its
    /// sections the batch size of that section's own model.
    pub fn batch(self) -> u32 {
        match self {
            AiModelId::Sprite | AiModelId::Auto => 1792,
            AiModelId::Pixie => 1706,
        }
    }

    /// Human-readable label used in status detail strings (TS :20-22).
    pub fn label(self) -> &'static str {
        match self {
            AiModelId::Auto => "Auto",
            AiModelId::Sprite => "sprite-100m",
            AiModelId::Pixie => "pixie-100m",
        }
    }
}

/// The four completion states (shared/types.ts :278 `AiCompletionState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiState {
    Disabled,
    Starting,
    Ready,
    Error,
}

/// Status snapshot broadcast on the watch channel — port of the `AiStatus`
/// interface (shared/types.ts :283-287). `endpoint` is populated only in the
/// `Ready` state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiStatus {
    pub state: AiState,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

impl AiStatus {
    fn new(state: AiState, detail: impl Into<String>) -> Self {
        AiStatus {
            state,
            detail: detail.into(),
            endpoint: None,
        }
    }

    fn ready(detail: impl Into<String>, endpoint: impl Into<String>) -> Self {
        AiStatus {
            state: AiState::Ready,
            detail: detail.into(),
            endpoint: Some(endpoint.into()),
        }
    }
}

/// A fill-in-the-middle request — port of `InfillRequest` (shared/types.ts
/// :289-296). `single_line` maps to the TS `singleLine` (default `false`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfillRequest {
    pub prefix: String,
    pub suffix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Single-line mode: the server stops at the first newline — lower latency,
    /// CLion-style one-line ghost text (shared/types.ts :293-295).
    #[serde(default)]
    pub single_line: bool,
}

/// The one field we read back from a `/infill` response — port of
/// `InfillResult` (shared/types.ts :298-300).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfillResult {
    pub content: String,
}
