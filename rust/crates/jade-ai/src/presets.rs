//! The router-mode model preset file.
//!
//! Jade runs **one** `llama-server`, in router mode, serving two kinds of model:
//!
//! | preset | model | serves |
//! |---|---|---|
//! | [`FIM_MODEL`] | the GGUF of a tier chosen by name (pixie-100m or sprite-100m) | ghost text, over `/infill` |
//! | [`FIM_PIXIE_MODEL`] | pixie-100m (only with [`AiModelId::Auto`]) | ghost text in Python files |
//! | [`FIM_SPRITE_MODEL`] | sprite-100m (only with [`AiModelId::Auto`]) | ghost text in all other files |
//! | [`CHAT_MODEL`] | an instruct GGUF | Explain / Visualize, over `/v1/chat/completions` |
//!
//! A tier chosen by name writes one FIM section, [`FIM_MODEL`], so the file
//! holds two models. `Auto` writes [`FIM_PIXIE_MODEL`] and [`FIM_SPRITE_MODEL`],
//! each only when its GGUF is on disk, so the file holds up to three.
//! [`AiModelId::fim_presets`] decides which sections exist, and
//! [`AiModelId::route`] decides which one a request names.
//!
//! A FIM model and a chat model are both needed because one cannot do both
//! jobs. Asked to chat, a base
//! or FIM model produces control-token noise rather than prose: llama-server
//! wraps the prompt in a generic ChatML template, the model has no instruction
//! tuning, and its EOS (`<|endoftext|>`) does not match the template's turn
//! terminator (`<|im_end|>`), so it emits `<|im_end|><|im_start|>assistant` on a
//! loop until the token budget runs out.
//!
//! One *server* is enough because llama.cpp's router loads a preset on demand
//! and holds at most `--models-max` at once. An idle Jade therefore holds no
//! weights, and asking for an explanation costs one load rather than a second
//! supervised process.
//!
//! The file is an INI whose section name is the id a client selects with the
//! request's `model` field, and whose keys are `llama-server`'s long options
//! with the leading dashes removed (`common/preset.cpp`, `load_from_ini`).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::AiModelId;

/// The `model` id for fill-in-the-middle requests to a tier chosen by name.
/// It is also the one FIM section of a preset file from a Jade before `Auto`,
/// so the backend retries a refused `Auto` request on it.
pub const FIM_MODEL: &str = "jade-fim";
/// The `model` id `Auto` sends for a file that is not Python (sprite-100m).
pub const FIM_SPRITE_MODEL: &str = "jade-fim-sprite";
/// The `model` id `Auto` sends for a Python file (pixie-100m).
pub const FIM_PIXIE_MODEL: &str = "jade-fim-pixie";
/// The `model` id for chat requests.
pub const CHAT_MODEL: &str = "jade-chat";

/// How many presets the router may hold loaded at once: every FIM preset of
/// the tier, plus the chat preset. That is 2 for a tier chosen by name and up
/// to 3 for `Auto`. A lower limit would make the router unload one model to
/// load the other each time the user moves between a `.py` and a `.cpp` tab.
pub fn models_max(fim: AiModelId) -> usize {
    fim.fim_presets().len() + 1
}

/// Instruct tiers for the chat preset.
///
/// The default tier is the newest Qwen instruct generation: verified on this
/// machine (2026-08-18, llama-server 9960) to load via `-hf`, follow a JSON
/// schema under grammar constraint, and write clean prose with no thinking
/// tags — the 2507 Instruct line has no thinking mode to leak. The other two
/// tiers stay on Qwen2.5-Coder for now: the non-2507 Qwen3 hybrids default to
/// thinking mode, whose `<think>` blocks would land in the card as prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatTier {
    /// Qwen2.5-Coder 1.5B Instruct, about 1.6GB. It names what a fragment
    /// does, but rarely says how, and it ignores a length target.
    Fast,
    /// Qwen3 4B Instruct 2507, about 4.3GB. The default: the newest small
    /// instruct tier, and the smallest that follows the prompt's structure
    /// and length instead of answering in one flat sentence.
    #[default]
    Balanced,
    /// Qwen2.5-Coder 7B Instruct, about 8.1GB.
    Best,
}

impl ChatTier {
    /// The `-hf`-style reference. A `:QUANT` tag after the repo selects the
    /// file, exactly as on the `llama-server -hf` command line.
    pub fn repo(self) -> &'static str {
        match self {
            ChatTier::Fast => "ggml-org/Qwen2.5-Coder-1.5B-Instruct-Q8_0-GGUF",
            ChatTier::Balanced => "unsloth/Qwen3-4B-Instruct-2507-GGUF:Q8_0",
            ChatTier::Best => "ggml-org/Qwen2.5-Coder-7B-Instruct-Q8_0-GGUF",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ChatTier::Fast => "Qwen2.5-Coder 1.5B Instruct",
            ChatTier::Balanced => "Qwen3 4B Instruct 2507",
            ChatTier::Best => "Qwen2.5-Coder 7B Instruct",
        }
    }

    /// Rough download and resident size, for the "this will fetch N" message.
    pub fn approx_gb(self) -> f32 {
        match self {
            ChatTier::Fast => 1.6,
            ChatTier::Balanced => 4.3,
            ChatTier::Best => 8.1,
        }
    }
}

/// Where the generated preset file lives.
pub fn default_path() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".config/jade/models.ini")
}

/// Render the preset file.
///
/// Pure, so the exact bytes handed to `llama-server` are testable — a silently
/// malformed section makes the router refuse to start with only a parse error
/// naming the file.
///
/// One FIM section for each entry of [`AiModelId::fim_presets`], each with the
/// GGUF and the batch size of its own model, then the chat section.
pub fn render(fim: AiModelId, chat: ChatTier) -> String {
    render_sections(&fim.fim_presets(), chat)
}

fn render_sections(fims: &[(&'static str, AiModelId)], chat: ChatTier) -> String {
    let mut out = String::new();
    out.push_str(
        "; Generated by Jade. Edits are overwritten when the model tier changes.\n\
         ; Section name = the `model` id a request selects; keys are llama-server\n\
         ; long options without their leading dashes.\n\n",
    );

    for &(id, tier) in fims {
        let _ = writeln!(out, "[{id}]");
        // A GGUF on disk: `model`, never `hf-repo`, or the router tries to
        // download a filesystem path.
        let _ = writeln!(out, "model = {}", tier.model_path().display());
        // Full GPU offload (Metal), the model's own context window, and the
        // KV-prefix reuse the completion path depends on. The batch size is a
        // quality knob for FIM, not only throughput: llama-server derives how
        // much prefix `/infill` keeps from it (`n_prefix_take = 3*(n_batch/4)`).
        let batch = tier.batch();
        let _ = writeln!(out, "n-gpu-layers = 99");
        let _ = writeln!(out, "batch-size = {batch}");
        let _ = writeln!(out, "ubatch-size = {batch}");
        let _ = writeln!(out, "ctx-size = 0");
        let _ = writeln!(out, "cache-reuse = 256");
        out.push('\n');
    }

    let _ = writeln!(out, "[{CHAT_MODEL}]");
    let _ = writeln!(out, "hf-repo = {}", chat.repo());
    let _ = writeln!(out, "n-gpu-layers = 99");
    // A FIXED window, never 0 ("the model's own"): Qwen3's native window is
    // 262144 tokens, and a KV cache that size aborts llama_decode on Metal
    // ("Compute error", verified on the reference machine). 32768 is the
    // window the Explain budgets were sized against, and every tier here
    // serves at least that much.
    let _ = writeln!(out, "ctx-size = 32768");
    // One slot, so a request gets the model's WHOLE context window.
    //
    // llama-server divides `ctx-size` between `parallel` slots, and it defaults
    // to 4 — which quietly turns Qwen2.5-Coder's 32768 tokens into 8192 per
    // request. Explain is single-flight by construction, so the other three
    // slots buy nothing and cost three quarters of the context.
    let _ = writeln!(out, "parallel = 1");
    // Explicitly on: chat must use the model's OWN chat template, not
    // llama.cpp's generic ChatML fallback. This is the difference between
    // prose and control-token noise.
    let _ = writeln!(out, "jinja = true");
    out
}

/// Write the preset file, creating its directory. Returns the FIM presets the
/// file holds, so a status line can name exactly what the server serves.
pub fn write(
    path: &Path,
    fim: AiModelId,
    chat: ChatTier,
) -> std::io::Result<Vec<(&'static str, AiModelId)>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let fims = fim.fim_presets();
    std::fs::write(path, render_sections(&fims, chat))?;
    Ok(fims)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(ini: &str) -> Vec<(String, Vec<(String, String)>)> {
        let mut out: Vec<(String, Vec<(String, String)>)> = Vec::new();
        for line in ini.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with(';') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                out.push((name.to_string(), Vec::new()));
            } else if let Some((k, v)) = line.split_once('=') {
                out.last_mut()
                    .expect("a key before any section")
                    .1
                    .push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        out
    }

    fn names(ini: &str) -> Vec<String> {
        parse(ini).into_iter().map(|(n, _)| n).collect()
    }

    fn key(section: &[(String, String)], key: &str) -> Option<String> {
        section.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    /// Env vars are process-global and the harness runs tests on parallel
    /// threads, so a test that moves the GGUF paths holds this lock.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Both GGUF paths pointed into a fresh temp dir, through
    /// `JADE_SPRITE_MODEL` and `JADE_PIXIE_MODEL`, so no result depends on the
    /// files in `$HOME/models`. A file exists only when its flag says so.
    /// Dropping it clears the vars and the dir, then releases the lock.
    struct Ggufs {
        sprite: PathBuf,
        pixie: PathBuf,
        dir: PathBuf,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl Ggufs {
        fn new(tag: &str, sprite: bool, pixie: bool) -> Ggufs {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = std::env::temp_dir()
                .join(format!("jade-presets-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let sprite_path = dir.join("sprite.gguf");
            let pixie_path = dir.join("pixie.gguf");
            if sprite {
                std::fs::write(&sprite_path, b"").unwrap();
            }
            if pixie {
                std::fs::write(&pixie_path, b"").unwrap();
            }
            std::env::set_var("JADE_SPRITE_MODEL", &sprite_path);
            std::env::set_var("JADE_PIXIE_MODEL", &pixie_path);
            Ggufs {
                sprite: sprite_path,
                pixie: pixie_path,
                dir,
                _lock: lock,
            }
        }
    }

    impl Drop for Ggufs {
        fn drop(&mut self) {
            std::env::remove_var("JADE_SPRITE_MODEL");
            std::env::remove_var("JADE_PIXIE_MODEL");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn both_presets_are_emitted_with_the_ids_requests_select() {
        let ini = render(AiModelId::Sprite, ChatTier::Fast);
        let secs = parse(&ini);
        let names: Vec<&str> = secs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec![FIM_MODEL, CHAT_MODEL]);
    }

    /// A tier chosen by name never gets the `Auto` sections, whatever is on
    /// disk: one FIM section with its own GGUF and batch size, one chat
    /// section, and room for exactly those two.
    #[test]
    fn a_named_tier_renders_one_fim_section() {
        let files = Ggufs::new("named", true, true);
        for (tier, path, batch) in [
            (AiModelId::Sprite, &files.sprite, "1792"),
            (AiModelId::Pixie, &files.pixie, "1706"),
        ] {
            let ini = render(tier, ChatTier::Fast);
            assert_eq!(names(&ini), vec![FIM_MODEL, CHAT_MODEL], "{tier:?}");
            assert_eq!(models_max(tier), 2, "{tier:?}");
            let fim = parse(&ini).into_iter().next().unwrap().1;
            assert_eq!(key(&fim, "model"), Some(path.display().to_string()));
            assert_eq!(key(&fim, "batch-size").as_deref(), Some(batch));
        }
    }

    /// `Auto` with both GGUFs on disk: pixie and sprite, each with its OWN
    /// GGUF and batch size. A section that took the batch of the other model
    /// would cut the prompt the model trained on.
    #[test]
    fn auto_renders_a_section_for_each_model() {
        let files = Ggufs::new("auto-both", true, true);
        let ini = render(AiModelId::Auto, ChatTier::Fast);
        assert_eq!(names(&ini), vec![FIM_PIXIE_MODEL, FIM_SPRITE_MODEL, CHAT_MODEL]);
        assert_eq!(models_max(AiModelId::Auto), 3);

        let secs = parse(&ini);
        let sec = |id: &str| secs.iter().find(|(n, _)| n == id).unwrap().1.clone();

        let pixie = sec(FIM_PIXIE_MODEL);
        assert_eq!(key(&pixie, "model"), Some(files.pixie.display().to_string()));
        assert_eq!(key(&pixie, "batch-size").as_deref(), Some("1706"));
        assert_eq!(key(&pixie, "ubatch-size").as_deref(), Some("1706"));

        let sprite = sec(FIM_SPRITE_MODEL);
        assert_eq!(key(&sprite, "model"), Some(files.sprite.display().to_string()));
        assert_eq!(key(&sprite, "batch-size").as_deref(), Some("1792"));
        assert_eq!(key(&sprite, "ubatch-size").as_deref(), Some("1792"));

        // Each FIM section keeps the shared keys.
        for s in [pixie, sprite] {
            assert_eq!(key(&s, "n-gpu-layers").as_deref(), Some("99"));
            assert_eq!(key(&s, "ctx-size").as_deref(), Some("0"));
            assert_eq!(key(&s, "cache-reuse").as_deref(), Some("256"));
        }
    }

    /// `Auto` writes a section only for a GGUF that exists. A section for a
    /// missing file would make the router fail each request that named it.
    /// With neither file the list is empty, and the backend refuses to start.
    #[test]
    fn auto_leaves_out_a_model_whose_gguf_is_missing() {
        for (sprite, pixie, want) in [
            (false, true, vec![FIM_PIXIE_MODEL, CHAT_MODEL]),
            (true, false, vec![FIM_SPRITE_MODEL, CHAT_MODEL]),
            (false, false, vec![CHAT_MODEL]),
        ] {
            let _files = Ggufs::new("auto-one", sprite, pixie);
            let ini = render(AiModelId::Auto, ChatTier::Fast);
            assert_eq!(names(&ini), want, "sprite={sprite} pixie={pixie}");
            assert_eq!(models_max(AiModelId::Auto), want.len());
        }
    }

    /// `write` reports the sections it wrote, which the status line names.
    #[test]
    fn write_returns_the_fim_presets_in_the_file() {
        let files = Ggufs::new("write", true, false);
        let path = files.dir.join("cfg").join("models.ini");
        let wrote = write(&path, AiModelId::Auto, ChatTier::Fast).unwrap();
        assert_eq!(wrote, vec![(FIM_SPRITE_MODEL, AiModelId::Sprite)]);
        let ini = std::fs::read_to_string(&path).unwrap();
        assert_eq!(names(&ini), vec![FIM_SPRITE_MODEL, CHAT_MODEL]);
    }

    /// The chat preset must serve an INSTRUCT model and turn jinja on. Either
    /// one wrong reproduces the control-token loop this file exists to avoid.
    #[test]
    fn the_chat_preset_is_instruct_and_uses_the_models_own_template() {
        for tier in [ChatTier::Fast, ChatTier::Balanced, ChatTier::Best] {
            let ini = render(AiModelId::Sprite, tier);
            let chat = parse(&ini)
                .into_iter()
                .find(|(n, _)| n == CHAT_MODEL)
                .unwrap()
                .1;
            let repo = chat.iter().find(|(k, _)| k == "hf-repo").unwrap();
            assert!(repo.1.contains("-Instruct-"), "not an instruct repo: {}", repo.1);
            assert_eq!(
                chat.iter().find(|(k, _)| k == "jinja").map(|(_, v)| v.as_str()),
                Some("true"),
                "jinja must be on or llama.cpp uses a generic ChatML template"
            );
        }
    }

    /// Every FIM model is a GGUF on disk, so every FIM section uses `model =`
    /// and never `hf-repo =`. The wrong key makes the router try to download
    /// a filesystem path.
    #[test]
    fn every_fim_section_points_at_a_gguf_by_path() {
        let _files = Ggufs::new("by-path", true, true);
        for tier in [AiModelId::Sprite, AiModelId::Pixie, AiModelId::Auto] {
            let ini = render(tier, ChatTier::Fast);
            for (name, keys) in parse(&ini) {
                if name == CHAT_MODEL {
                    continue;
                }
                assert!(key(&keys, "model").is_some(), "{tier:?} [{name}]");
                assert!(key(&keys, "hf-repo").is_none(), "{tier:?} [{name}]");
            }
        }
    }

    /// `/infill` derives how much prefix it keeps from the batch size, so the
    /// per-tier value has to survive into the preset.
    #[test]
    fn the_fim_batch_size_is_carried_through() {
        let ini = render(AiModelId::Sprite, ChatTier::Fast);
        let fim = parse(&ini).into_iter().next().unwrap().1;
        let batch = AiModelId::Sprite.batch().to_string();
        assert_eq!(
            fim.iter().find(|(k, _)| k == "batch-size").map(|(_, v)| v.clone()),
            Some(batch.clone())
        );
        assert_eq!(
            fim.iter().find(|(k, _)| k == "ubatch-size").map(|(_, v)| v.clone()),
            Some(batch)
        );
    }

    /// Keys are long options with the dashes stripped; a stray `--` makes the
    /// router reject the whole file.
    #[test]
    fn no_key_carries_leading_dashes() {
        let ini = render(AiModelId::Sprite, ChatTier::Fast);
        for (_, keys) in parse(&ini) {
            for (k, _) in keys {
                assert!(!k.starts_with('-'), "key {k:?} has leading dashes");
            }
        }
    }

    /// The chat window must be FIXED, never 0 ("the model's own"): Qwen3's
    /// native 262k window makes a KV cache that aborts llama_decode on Metal.
    #[test]
    fn the_chat_preset_pins_a_fixed_context_window() {
        let ini = render(AiModelId::Sprite, ChatTier::Balanced);
        let chat = parse(&ini)
            .into_iter()
            .find(|(n, _)| n == CHAT_MODEL)
            .unwrap()
            .1;
        assert_eq!(
            chat.iter().find(|(k, _)| k == "ctx-size").map(|(_, v)| v.as_str()),
            Some("32768"),
            "ctx-size 0 with a 262k-window model is a Metal OOM"
        );
    }

    /// llama-server splits the context window between parallel slots, so
    /// leaving the default of 4 would give a request a quarter of the window.
    #[test]
    fn the_chat_preset_asks_for_a_single_slot() {
        let ini = render(AiModelId::Sprite, ChatTier::Balanced);
        let chat = parse(&ini)
            .into_iter()
            .find(|(n, _)| n == CHAT_MODEL)
            .unwrap()
            .1;
        assert_eq!(
            chat.iter().find(|(k, _)| k == "parallel").map(|(_, v)| v.as_str()),
            Some("1")
        );
    }

    /// The default has to be the tier that actually follows the prompt. The
    /// 1.5B answers in one flat sentence however the prompt is written, and
    /// the newest instruct generation is preferred over Qwen2.5.
    #[test]
    fn the_default_chat_tier_is_the_latest_qwen() {
        assert_eq!(ChatTier::default(), ChatTier::Balanced);
        assert!(ChatTier::default().repo().contains("Qwen3-4B-Instruct-2507"));
        // Never a Thinking variant: `<think>` blocks would land in the card.
        assert!(!ChatTier::default().repo().contains("Thinking"));
    }

    #[test]
    fn tiers_are_ordered_by_size() {
        assert!(ChatTier::Fast.approx_gb() < ChatTier::Balanced.approx_gb());
        assert!(ChatTier::Balanced.approx_gb() < ChatTier::Best.approx_gb());
    }
}
