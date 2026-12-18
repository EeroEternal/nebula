//! Prompt → block hashes for prefix-affinity routing (P1c).
//!
//! Loads HuggingFace tokenizers from `NEBULA_ROUTER_TOKENIZER_DIR`
//! (`<dir>/<model_name>/tokenizer.json` or `<dir>/<model_uid>/…`), encodes
//! with special tokens enabled (matching vLLM's prompt tokenization) and
//! chains the vLLM-compatible block hashes.
//!
//! Chat bodies (`/v1/chat/completions`) are rendered with the model's
//! `chat_template` (from `tokenizer_config.json`, precompiled once per model)
//! via mini-jinja — including special tokens (`bos_token`, `eos_token`,
//! `pad_token`, `unk_token`), `tojson`, Python string methods, whitespace
//! control, and per-request `chat_template_kwargs` (such as `thinking` /
//! `enable_thinking` / `reasoning_effort` on DeepSeek-V4.1-Flash & Qwen3) —
//! then tokenized with `add_special_tokens=false`, matching
//! `tokenizer.apply_chat_template(messages, tokenize=True, **kwargs)`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use dashmap::DashMap;
use sha2::{Digest, Sha256};
use tokenizers::Tokenizer;

use crate::kv_hash::{compute_block_hashes, DEFAULT_BLOCK_SIZE};

const DEFAULT_SEG_TOKEN_CACHE_CAP: usize = 65_536;
const MIN_CACHED_SEG_BYTES: usize = 16;

struct CachedChatTemplate {
    env: minijinja::Environment<'static>,
    bos_token: Option<String>,
    eos_token: Option<String>,
    pad_token: Option<String>,
    unk_token: Option<String>,
}

pub struct PromptHasher {
    dir: Option<String>,
    cache: DashMap<String, Option<Arc<Tokenizer>>>,
    templates: DashMap<String, Option<Arc<CachedChatTemplate>>>,
    block_size: usize,
    model_block_sizes: DashMap<String, usize>,
    model_tokenizer_modes: DashMap<String, String>,
    /// Lock-free bounded SHA-256 segmented tokenization cache for multi-turn Agent prompts
    /// (`EvolvingInfra` seg-cache: caches per-turn segments split at verified special-token
    /// boundaries so 100K+ histories avoid re-running BPE on unchanged turns).
    seg_token_cache: DashMap<[u8; 32], Arc<Vec<u32>>>,
    seg_cache_cap: usize,
    seg_cache_hits: AtomicU64,
    seg_cache_misses: AtomicU64,
}

/// jinja2's `tojson`, which is what every HuggingFace chat template means by `| tojson`.
///
/// jinja2 renders `json.dumps(value)` (default separators, `ensure_ascii=True`) and then
/// escapes the HTML-sensitive characters. minijinja's own filter (feature `json`) emits
/// compact, unescaped JSON, so the rendered prompt would differ from the engine's
/// `apply_chat_template` byte for byte and none of the block hashes would ever match.
/// Key order also has to survive: Python dicts keep insertion order, so `serde_json` is
/// built with `preserve_order` in this crate and this function must not re-sort.
fn py_json_dumps(value: &minijinja::Value) -> String {
    let compact = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    let mut out = String::with_capacity(compact.len() + 16);
    let mut in_str = false;
    let mut escaped = false;
    for ch in compact.chars() {
        if in_str {
            if escaped {
                escaped = false;
                out.push(ch);
                continue;
            }
            match ch {
                '\\' => {
                    escaped = true;
                    out.push(ch);
                }
                '"' => {
                    in_str = false;
                    out.push(ch);
                }
                '<' => out.push_str("\\u003c"),
                '>' => out.push_str("\\u003e"),
                '&' => out.push_str("\\u0026"),
                '\'' => out.push_str("\\u0027"),
                c if (c as u32) > 0x7f => push_py_unicode_escape(&mut out, c),
                c => out.push(c),
            }
        } else {
            match ch {
                '"' => {
                    in_str = true;
                    out.push(ch);
                }
                ':' => out.push_str(": "),
                ',' => out.push_str(", "),
                c => out.push(c),
            }
        }
    }
    out
}

fn push_py_unicode_escape(out: &mut String, ch: char) {
    let mut buf = [0u16; 2];
    for unit in ch.encode_utf16(&mut buf) {
        out.push_str(&format!("\\u{unit:04x}"));
    }
}

/// Python `str` methods that real chat templates call.
///
/// Qwen3 / DeepSeek templates call `.startswith("<tool_response>")` to detect tool results,
/// and minijinja exposes no string methods at all, so a tool-bearing body fails to render:
/// `chat_ids` returns `None`, prefix affinity silently degrades to `no_signal`, and the
/// Tool-Pause pin has no token prefix to pin. Deliberately a subset - extend it from a real
/// template that fails, not speculatively.
fn py_str_method(
    value: &minijinja::Value,
    method: &str,
    args: &[minijinja::Value],
) -> Option<Result<minijinja::Value, minijinja::Error>> {
    let s = value.as_str()?;
    let arg = |i: usize| args.get(i).and_then(|v| v.as_str()).map(str::to_string);
    let text = |t: String| Some(Ok(minijinja::Value::from(t)));
    let truth = |b: bool| Some(Ok(minijinja::Value::from(b)));
    let strip = |left: bool, right: bool| -> String {
        let chars = arg(0);
        match (left, right, chars) {
            (true, true, Some(chars)) => s.trim_matches(|c| chars.contains(c)).to_string(),
            (true, false, Some(chars)) => s.trim_start_matches(|c| chars.contains(c)).to_string(),
            (false, true, Some(chars)) => s.trim_end_matches(|c| chars.contains(c)).to_string(),
            (true, true, None) => s.trim().to_string(),
            (true, false, None) => s.trim_start().to_string(),
            _ => s.trim_end().to_string(),
        }
    };
    match method {
        "startswith" | "endswith" => {
            let starts = method == "startswith";
            let test = |p: &str| {
                if starts {
                    s.starts_with(p)
                } else {
                    s.ends_with(p)
                }
            };
            let v = args.first()?;
            // A plain string first: iterating a string yields chars, not prefixes.
            if let Some(p) = v.as_str() {
                return truth(test(p));
            }
            let it = v.try_iter().ok()?;
            truth(
                it.filter_map(|x| x.as_str().map(str::to_string))
                    .any(|p| test(&p)),
            )
        }
        "strip" => text(strip(true, true)),
        "lstrip" => text(strip(true, false)),
        "rstrip" => text(strip(false, true)),
        "lower" => text(s.to_lowercase()),
        "upper" => text(s.to_uppercase()),
        "capitalize" => {
            let mut it = s.chars();
            text(match it.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), it.as_str().to_lowercase()),
                None => String::new(),
            })
        }
        "replace" => {
            let from = arg(0)?;
            let to = arg(1).unwrap_or_default();
            text(match args.get(2).and_then(|v| v.as_i64()) {
                Some(limit) if limit >= 0 => s.replacen(&from, &to, limit as usize),
                _ => s.replace(&from, &to),
            })
        }
        "split" | "rsplit" => {
            let parts: Vec<String> = match arg(0).filter(|p| !p.is_empty()) {
                // Whitespace splitting (Python's `str.split()`); maxsplit is not used by
                // any template we run, so it is ignored rather than approximated.
                None => s.split_whitespace().map(str::to_string).collect(),
                Some(sep) => s.split(sep.as_str()).map(str::to_string).collect(),
            };
            Some(Ok(minijinja::Value::from_serialize(parts)))
        }
        "find" | "rfind" => {
            let sub = arg(0)?;
            let byte = if method == "find" {
                s.find(&sub)
            } else {
                s.rfind(&sub)
            };
            // Python reports a character index, -1 on miss.
            let idx = byte
                .map(|b| s[..b].chars().count() as i64)
                .unwrap_or(-1);
            Some(Ok(minijinja::Value::from(idx)))
        }
        "count" => {
            let sub = arg(0)?;
            let n = if sub.is_empty() {
                0
            } else {
                s.matches(sub.as_str()).count()
            };
            Some(Ok(minijinja::Value::from(n as u64)))
        }
        "join" => {
            let items: Vec<String> = args
                .first()
                .and_then(|v| v.try_iter().ok())
                .map(|it| {
                    it.filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            text(items.join(s))
        }
        _ => Some(Err(minijinja::Error::new(
            minijinja::ErrorKind::UnknownMethod,
            format!(
                "chat template used unsupported string method '{method}' (extend py_str_method in prompt_hash.rs)"
            ),
        ))),
    }
}

/// Built-in fallback template for `--tokenizer-mode deepseek_v41` when a repackaged
/// model directory omits `chat_template` in `tokenizer_config.json`.
///
/// Matches the canonical `DeepSeek-V4.1/encoding/encoding.py` and `xengine` `xe-tokenizer`
/// wire format (`<｜System｜>`, `<｜User｜>`, `<｜Assistant｜></think>...<｜end▁of▁sentence｜>`),
/// ensuring byte-for-byte prefix hash parity across single-turn and multi-turn Agent traces.
const DEEPSEEK_V41_FALLBACK_TEMPLATE: &str = r#"{{- bos_token if bos_token is defined else '<｜begin▁of▁sentence｜>' -}}
{%- for message in messages -%}
{%- if message['role'] == 'system' -%}
{{- '<｜System｜>' + message['content'] -}}
{%- elif message['role'] == 'user' -%}
{{- '<｜User｜>' + message['content'] -}}
{%- elif message['role'] == 'assistant' -%}
{{- '<｜Assistant｜></think>' + message['content'] + (eos_token if eos_token is defined else '<｜end▁of▁sentence｜>') -}}
{%- endif -%}
{%- endfor -%}
{%- if add_generation_prompt -%}
{%- if (thinking is defined and thinking) or (enable_thinking is defined and enable_thinking) -%}
{{- '<｜Assistant｜><think>' -}}
{%- else -%}
{{- '<｜Assistant｜></think>' -}}
{%- endif -%}
{%- endif -%}"#;

const CHATML_FALLBACK_TEMPLATE: &str = r#"{%- for message in messages -%}
{{- '<|im_start|>' + message['role'] + '\n' + message['content'] + '<|im_end|>\n' -}}
{%- endfor -%}
{%- if add_generation_prompt -%}
{{- '<|im_start|>assistant\n' -}}
{%- endif -%}"#;

/// Precompiled jinja2 environment (`'static`) as chat templates expect it:
/// `tojson` filter plus Python string methods, compiled once per model.
fn chat_env_owned(tpl: String) -> Result<minijinja::Environment<'static>, minijinja::Error> {
    let mut env = minijinja::Environment::new();
    env.add_filter("tojson", |v: minijinja::Value| py_json_dumps(&v));
    env.set_unknown_method_callback(|_, value, method, args| {
        if value.kind() == minijinja::value::ValueKind::Map {
            match (method, args) {
                ("get", [key] | [key, _]) => {
                    let item = value.get_item(key)?;
                    return Ok(if item.is_undefined() {
                        args.get(1)
                            .cloned()
                            .unwrap_or_else(|| minijinja::Value::from(()))
                    } else {
                        item
                    });
                }
                ("items", []) => {
                    let items = value
                        .try_iter()?
                        .map(|key| {
                            let item = value.get_item(&key)?;
                            Ok((key, item))
                        })
                        .collect::<Result<Vec<_>, minijinja::Error>>()?;
                    return Ok(minijinja::Value::from_serialize(items));
                }
                _ => {}
            }
        }
        py_str_method(value, method, args).unwrap_or_else(|| {
            Err(minijinja::Error::new(
                minijinja::ErrorKind::UnknownMethod,
                format!("unknown method: {method}"),
            ))
        })
    });
    env.add_template_owned("chat", tpl)?;
    Ok(env)
}

#[cfg(test)]
fn chat_env(tpl: &str) -> Result<minijinja::Environment<'static>, minijinja::Error> {
    chat_env_owned(tpl.to_string())
}

fn compact_tool_json(value: minijinja::Value) -> Result<String, minijinja::Error> {
    let mut json = serde_json::to_value(value).map_err(|_| {
        minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            "invalid tool schema",
        )
    })?;
    json.sort_all_objects();
    Ok(json.to_string())
}

fn extract_special_token(cfg: &serde_json::Value, key: &str) -> Option<String> {
    match cfg.get(key)? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Object(obj) => obj
            .get("content")
            .and_then(|c| c.as_str())
            .map(str::to_string),
        _ => None,
    }
}

fn build_cached_template(
    tpl: String,
    bos_token: Option<String>,
    eos_token: Option<String>,
    pad_token: Option<String>,
    unk_token: Option<String>,
) -> Option<Arc<CachedChatTemplate>> {
    let env = chat_env_owned(tpl).ok()?;
    Some(Arc::new(CachedChatTemplate {
        env,
        bos_token,
        eos_token,
        pad_token,
        unk_token,
    }))
}

fn build_chat_render_context(
    cached: &CachedChatTemplate,
    body: &serde_json::Value,
) -> Option<minijinja::Value> {
    let messages = body.get("messages")?;
    let mut ctx_map = serde_json::Map::new();
    if let Some(ref bos) = cached.bos_token {
        ctx_map.insert("bos_token".into(), serde_json::Value::String(bos.clone()));
    }
    if let Some(ref eos) = cached.eos_token {
        ctx_map.insert("eos_token".into(), serde_json::Value::String(eos.clone()));
    }
    if let Some(ref pad) = cached.pad_token {
        ctx_map.insert("pad_token".into(), serde_json::Value::String(pad.clone()));
    }
    if let Some(ref unk) = cached.unk_token {
        ctx_map.insert("unk_token".into(), serde_json::Value::String(unk.clone()));
    }
    ctx_map.insert(
        "add_generation_prompt".into(),
        serde_json::Value::Bool(true),
    );

    // Unpack per-request `chat_template_kwargs` (e.g. DeepSeek-V4.1-Flash `thinking: false`,
    // Qwen3 `enable_thinking: false`, `reasoning_effort`) matching vLLM / transformers.
    if let Some(kwargs) = body
        .get("chat_template_kwargs")
        .or_else(|| body.pointer("/extra_body/chat_template_kwargs"))
        .and_then(|v| v.as_object())
    {
        for (k, v) in kwargs {
            ctx_map.insert(k.clone(), v.clone());
        }
    }
    for key in ["enable_thinking", "thinking", "thinking_mode"] {
        if let Some(v) = body.get(key) {
            ctx_map.entry(key).or_insert_with(|| v.clone());
        }
    }
    if !ctx_map.contains_key("reasoning_effort") {
        if let Some(re) = body.get("reasoning_effort") {
            if !re.is_null() {
                ctx_map.insert("reasoning_effort".into(), re.clone());
            }
        }
    }

    // Core request fields always win over arbitrary kwargs.
    ctx_map.insert("messages".into(), messages.clone());
    ctx_map.insert(
        "tools".into(),
        body.get("tools")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    );
    ctx_map.insert(
        "documents".into(),
        body.get("documents")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    );
    Some(minijinja::Value::from_serialize(serde_json::Value::Object(
        ctx_map,
    )))
}

impl PromptHasher {
    pub fn from_env() -> Self {
        let seg_cache_cap = std::env::var("NEBULA_ROUTER_SEG_CACHE_CAP")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_SEG_TOKEN_CACHE_CAP);
        Self {
            dir: std::env::var("NEBULA_ROUTER_TOKENIZER_DIR").ok(),
            cache: DashMap::new(),
            templates: DashMap::new(),
            block_size: DEFAULT_BLOCK_SIZE,
            model_block_sizes: DashMap::new(),
            model_tokenizer_modes: DashMap::new(),
            seg_token_cache: DashMap::new(),
            seg_cache_cap,
            seg_cache_hits: AtomicU64::new(0),
            seg_cache_misses: AtomicU64::new(0),
        }
    }

    pub fn seg_cache_hits(&self) -> u64 {
        self.seg_cache_hits.load(Ordering::Relaxed)
    }

    pub fn seg_cache_misses(&self) -> u64 {
        self.seg_cache_misses.load(Ordering::Relaxed)
    }

    fn seg_cache_key(model_uid: &str, segment: &str) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(model_uid.as_bytes());
        h.update([0u8]);
        h.update(segment.as_bytes());
        h.finalize().into()
    }

    fn encode_segment_cached(
        &self,
        model_uid: &str,
        tk: &Tokenizer,
        segment: &str,
    ) -> Option<Vec<u32>> {
        if segment.is_empty() {
            return Some(Vec::new());
        }
        if self.seg_cache_cap == 0 || segment.len() < MIN_CACHED_SEG_BYTES {
            let enc = tk.encode(segment, false).ok()?;
            return Some(enc.get_ids().to_vec());
        }
        let key = Self::seg_cache_key(model_uid, segment);
        if let Some(hit) = self.seg_token_cache.get(&key) {
            self.seg_cache_hits.fetch_add(1, Ordering::Relaxed);
            return Some(hit.value().as_ref().clone());
        }
        self.seg_cache_misses.fetch_add(1, Ordering::Relaxed);
        let enc = tk.encode(segment, false).ok()?;
        let ids = enc.get_ids().to_vec();
        if self.seg_token_cache.len() >= self.seg_cache_cap {
            // Bounded 25% eviction to avoid unbounded growth under unique prompts.
            let target_drop = (self.seg_cache_cap / 4).max(1);
            let victim_keys: Vec<[u8; 32]> = self
                .seg_token_cache
                .iter()
                .take(target_drop)
                .map(|e| *e.key())
                .collect();
            for vk in victim_keys {
                self.seg_token_cache.remove(&vk);
            }
        }
        self.seg_token_cache.insert(key, Arc::new(ids.clone()));
        Some(ids)
    }

    /// Split a rendered chat string on verified special-token boundaries (without `lstrip`/`rstrip`)
    /// so every unchanged multi-turn segment hits `seg_token_cache` while staying 100% bit-exact
    /// with `tk.encode(rendered, false)`.
    fn encode_rendered_chat_segmented(
        &self,
        model_uid: &str,
        tk: &Tokenizer,
        rendered: &str,
        cached: &CachedChatTemplate,
    ) -> Option<Vec<u32>> {
        if self.seg_cache_cap == 0 || rendered.len() < MIN_CACHED_SEG_BYTES {
            let enc = tk.encode(rendered, false).ok()?;
            return Some(enc.get_ids().to_vec());
        }
        // Candidate turn-boundary delimiters that are registered special tokens without lstrip/rstrip.
        let mut delims: Vec<(&str, u32)> = Vec::new();
        let candidates = [
            cached.eos_token.as_deref(),
            Some("<|im_end|>"),
            Some("<|im_start|>"),
            Some("<｜end▁of▁sentence｜>"),
            Some("<｜System｜>"),
            Some("<｜User｜>"),
            Some("<｜Assistant｜>"),
            Some("<think>"),
            Some("</think>"),
        ];
        let decoder_added = tk.get_added_tokens_decoder();
        for cand in candidates.into_iter().flatten() {
            if cand.is_empty() || delims.iter().any(|(d, _)| *d == cand) {
                continue;
            }
            if let Some(id) = tk.token_to_id(cand) {
                if let Some(added) = decoder_added.get(&id) {
                    if added.special && !added.lstrip && !added.rstrip && !added.single_word {
                        delims.push((cand, id));
                    }
                }
            }
        }
        if delims.is_empty() {
            return self.encode_segment_cached(model_uid, tk, rendered);
        }

        let mut out = Vec::with_capacity(rendered.len() / 3);
        let mut cursor = 0usize;
        while cursor < rendered.len() {
            let rest = &rendered[cursor..];
            let mut earliest: Option<(usize, usize, u32)> = None;
            for &(d, id) in &delims {
                if let Some(pos) = rest.find(d) {
                    let replace = match earliest {
                        None => true,
                        Some((best_pos, best_len, _)) => {
                            pos < best_pos || (pos == best_pos && d.len() > best_len)
                        }
                    };
                    if replace {
                        earliest = Some((pos, d.len(), id));
                    }
                }
            }
            match earliest {
                Some((pos, dlen, id)) => {
                    if pos > 0 {
                        let seg = &rest[..pos];
                        let seg_ids = self.encode_segment_cached(model_uid, tk, seg)?;
                        out.extend_from_slice(&seg_ids);
                    }
                    out.push(id);
                    cursor += pos + dlen;
                }
                None => {
                    let seg_ids = self.encode_segment_cached(model_uid, tk, rest)?;
                    out.extend_from_slice(&seg_ids);
                    break;
                }
            }
        }
        Some(out)
    }

    /// Register a model-specific prefix block granularity (e.g., 16 for standard
    /// GQA, 64/128 for MLA / DeepSeek / TokenSpeed prefix granularity). Values of `0`
    /// are ignored so division/chunking is always well-defined.
    pub fn set_model_block_size(&self, model_uid: &str, block_size: usize) {
        if block_size > 0 {
            self.model_block_sizes
                .insert(model_uid.to_string(), block_size);
        }
    }

    pub fn clear_model_block_size(&self, model_uid: &str) {
        self.model_block_sizes.remove(model_uid);
    }

    /// Register a model's declared `tokenizer_mode` (`"deepseek_v41"`, `"chatml"`, `"auto"`).
    pub fn set_model_tokenizer_mode(&self, model_uid: &str, mode: &str) {
        let trimmed = mode.trim();
        if !trimmed.is_empty() {
            self.model_tokenizer_modes
                .insert(model_uid.to_string(), trimmed.to_string());
            // Clear any cached `None` template entry so fallback resolution re-runs.
            self.templates.retain(|k, _| !k.contains(model_uid));
        }
    }

    pub fn clear_model_tokenizer_mode(&self, model_uid: &str) {
        self.model_tokenizer_modes.remove(model_uid);
    }

    /// True if an explicit per-model `block_size` was configured from model spec.
    pub fn has_model_block_size(&self, model_uid: &str) -> bool {
        self.model_block_sizes
            .get(model_uid)
            .map(|e| *e.value() > 0)
            .unwrap_or(false)
    }

    /// Effective prefix block size for `model_uid` (defaults to `DEFAULT_BLOCK_SIZE` = 16).
    pub fn block_size_for(&self, model_uid: &str) -> usize {
        self.model_block_sizes
            .get(model_uid)
            .map(|e| *e.value())
            .filter(|&bs| bs > 0)
            .unwrap_or(self.block_size)
    }

    fn candidate_paths(
        &self,
        model_uid: &str,
        model_name: Option<&str>,
        file: &str,
    ) -> Vec<String> {
        let Some(dir) = self.dir.as_deref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(n) = model_name {
            out.push(format!("{dir}/{n}/{file}"));
        }
        out.push(format!("{dir}/{model_uid}/{file}"));
        out
    }

    fn tokenizer_for(&self, model_uid: &str, model_name: Option<&str>) -> Option<Arc<Tokenizer>> {
        #[cfg(test)]
        if let Some(hit) = self
            .cache
            .get(&format!("__test__/{model_uid}/tokenizer.json"))
        {
            return hit.value().clone();
        }
        let paths = self.candidate_paths(model_uid, model_name, "tokenizer.json");
        let key = paths.first()?.clone();
        if let Some(hit) = self.cache.get(&key) {
            return hit.value().clone();
        }
        let loaded = paths
            .iter()
            .find_map(|p| Tokenizer::from_file(p).ok())
            .map(Arc::new);
        self.cache.insert(key, loaded.clone());
        loaded
    }

    /// The model's precompiled chat template & special tokens (`tokenizer_config.json`),
    /// falling back to the declared `tokenizer_mode` (`deepseek_v41` / `chatml`) when
    /// `tokenizer_config.json` omits `chat_template`.
    fn chat_template_for(
        &self,
        model_uid: &str,
        model_name: Option<&str>,
    ) -> Option<Arc<CachedChatTemplate>> {
        #[cfg(test)]
        if let Some(hit) = self
            .templates
            .get(&format!("__test__/{model_uid}/tokenizer_config.json"))
        {
            return hit.value().clone();
        }
        let mode = self
            .model_tokenizer_modes
            .get(model_uid)
            .map(|e| e.value().clone());
        let paths = self.candidate_paths(model_uid, model_name, "tokenizer_config.json");
        let cache_key = match (paths.first(), mode.as_deref()) {
            (Some(p), Some(m)) => format!("{p}#{m}"),
            (Some(p), None) => p.clone(),
            (None, _) => return None,
        };
        if let Some(hit) = self.templates.get(&cache_key) {
            return hit.value().clone();
        }

        let mut bos_token = None;
        let mut eos_token = None;
        let mut pad_token = None;
        let mut unk_token = None;
        let mut tpl_str: Option<String> = None;

        for p in &paths {
            let Ok(file) = std::fs::File::open(p) else {
                continue;
            };
            let Ok(v) = serde_json::from_reader::<_, serde_json::Value>(file) else {
                continue;
            };
            bos_token = extract_special_token(&v, "bos_token").or(bos_token);
            eos_token = extract_special_token(&v, "eos_token").or(eos_token);
            pad_token = extract_special_token(&v, "pad_token").or(pad_token);
            unk_token = extract_special_token(&v, "unk_token").or(unk_token);
            if let Some(raw_tpl) = v.get("chat_template") {
                tpl_str = match raw_tpl {
                    serde_json::Value::String(s) => Some(s.clone()),
                    serde_json::Value::Array(a) => a
                        .iter()
                        .find(|t| t.get("name").and_then(|n| n.as_str()) == Some("default"))
                        .or_else(|| a.first())
                        .and_then(|t| t.get("template"))
                        .and_then(|t| t.as_str())
                        .map(str::to_string),
                    _ => None,
                };
                if tpl_str.is_some() {
                    break;
                }
            }
        }

        if tpl_str.is_none() && mode.as_deref() == Some("deepseek_v41") {
            tpl_str = self
                .candidate_paths(model_uid, model_name, "chat_template.jinja")
                .iter()
                .find_map(|path| std::fs::read_to_string(path).ok());
        }
        if tpl_str.is_none() {
            tpl_str = match mode.as_deref() {
                Some("deepseek_v41") => Some(DEEPSEEK_V41_FALLBACK_TEMPLATE.to_string()),
                Some("chatml") => Some(CHATML_FALLBACK_TEMPLATE.to_string()),
                _ => None,
            };
        }

        let mut loaded = tpl_str
            .and_then(|tpl| build_cached_template(tpl, bos_token, eos_token, pad_token, unk_token));
        if mode.as_deref() == Some("deepseek_v41") {
            if let Some(cached) = loaded.as_mut().and_then(Arc::get_mut) {
                cached.env.add_filter("tojson", compact_tool_json);
            }
        }
        self.templates.insert(cache_key, loaded.clone());
        loaded
    }

    /// Chain vLLM-compatible block hashes from already-tokenized `ids` using
    /// the default block size (`DEFAULT_BLOCK_SIZE`).
    pub fn hashes_from_ids(&self, ids: &[u32]) -> Vec<[u8; 32]> {
        compute_block_hashes(ids, self.block_size)
    }

    /// Chain block hashes from `ids` using `model_uid`'s configured block size
    /// (`block_size_for(model_uid)`, defaulting to 16).
    pub fn hashes_from_ids_for_model(&self, model_uid: &str, ids: &[u32]) -> Vec<[u8; 32]> {
        compute_block_hashes(ids, self.block_size_for(model_uid))
    }

    /// Tokenize `prompt` and chain its block hashes. `None` when no tokenizer
    /// is available for the model (caller falls back visibly).
    #[cfg(test)]
    pub fn prompt_hashes(
        &self,
        model_uid: &str,
        model_name: Option<&str>,
        prompt: &str,
    ) -> Option<Vec<[u8; 32]>> {
        let ids = self.prompt_ids(model_uid, model_name, prompt)?;
        Some(self.hashes_from_ids_for_model(model_uid, &ids))
    }

    /// Token ids for the raw prompt (used by Nebula KV manager lookup).
    pub fn prompt_ids(
        &self,
        model_uid: &str,
        model_name: Option<&str>,
        prompt: &str,
    ) -> Option<Vec<u32>> {
        let tk = self.tokenizer_for(model_uid, model_name)?;
        let enc = tk.encode(prompt, true).ok()?;
        Some(enc.get_ids().to_vec())
    }

    /// Render a chat body (transformers-compatible subset + special tokens +
    /// `chat_template_kwargs`) using the model's precompiled template and return
    /// its token ids (used by both block hashing and Nebula KV manager lookup).
    pub fn chat_ids(
        &self,
        model_uid: &str,
        model_name: Option<&str>,
        body: &serde_json::Value,
    ) -> Option<Vec<u32>> {
        let tk = self.tokenizer_for(model_uid, model_name)?;
        let cached = self.chat_template_for(model_uid, model_name)?;
        let mut normalized;
        let body = if self
            .model_tokenizer_modes
            .get(model_uid)
            .is_some_and(|m| m.value() == "deepseek_v41")
            && body
                .get("messages")?
                .as_array()?
                .iter()
                .any(|m| m.get("tool_calls").is_some())
        {
            normalized = body.clone();
            for message in normalized.get_mut("messages")?.as_array_mut()? {
                if let Some(calls) = message.get_mut("tool_calls").and_then(|v| v.as_array_mut()) {
                    for call in calls {
                        if let Some(args) = call.pointer_mut("/function/arguments") {
                            if let Some(text) = args.as_str() {
                                *args = serde_json::from_str(text).ok()?;
                            }
                        }
                    }
                }
            }
            &normalized
        } else {
            body
        };
        let ctx = build_chat_render_context(&cached, body)?;
        let rendered = cached.env.get_template("chat").ok()?.render(ctx).ok()?;
        // apply_chat_template tokenizes the rendered string with
        // add_special_tokens=false (special tokens come from the template).
        self.encode_rendered_chat_segmented(model_uid, &tk, rendered.as_str(), &cached)
    }

    /// Render a chat body (transformers-compatible subset) and chain its
    /// block hashes using the model's configured block size.
    #[cfg(test)]
    pub fn chat_hashes(
        &self,
        model_uid: &str,
        model_name: Option<&str>,
        body: &serde_json::Value,
    ) -> Option<Vec<[u8; 32]>> {
        let ids = self.chat_ids(model_uid, model_name, body)?;
        Some(self.hashes_from_ids_for_model(model_uid, &ids))
    }

    #[cfg(test)]
    pub(crate) fn seed_for_test(&self, model_uid: &str, tk: Tokenizer, tpl: &str) {
        self.seed_for_test_with_tokens(model_uid, tk, tpl, None, None);
    }

    #[cfg(test)]
    pub(crate) fn seed_for_test_with_tokens(
        &self,
        model_uid: &str,
        tk: Tokenizer,
        tpl: &str,
        bos_token: Option<&str>,
        eos_token: Option<&str>,
    ) {
        self.cache.insert(
            format!("__test__/{model_uid}/tokenizer.json"),
            Some(Arc::new(tk)),
        );
        let cached = build_cached_template(
            tpl.to_string(),
            bos_token.map(str::to_string),
            eos_token.map(str::to_string),
            None,
            None,
        );
        self.templates.insert(
            format!("__test__/{model_uid}/tokenizer_config.json"),
            cached,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionary_methods_and_compact_tool_schema() {
        let mut env=chat_env(r#"{% for k,v in x.items() %}{{ k }}{{ v }}{% endfor %}{{x.get("fallback","ok")}}{% if x.get("z") is none %}none{% endif %}{{x|tojson}}"#).expect("valid template");
        env.add_filter("tojson", compact_tool_json);
        let rendered = env
            .get_template("chat")
            .expect("chat template")
            .render(serde_json::json!({"x":{"b":2,"a":1}}))
            .expect("render dictionary");
        assert_eq!(rendered, r#"b2a1oknone{"a":1,"b":2}"#);
    }

    const QWENISH: &str = r#"{%- if messages[0]['role'] == 'system' %}
{{- '<|im_start|>system\n' + messages[0]['content'] + '<|im_end|>\n' }}
{%- else %}
{{- '<|im_start|>system\nYou are a helpful assistant.<|im_end|>\n' }}
{%- endif %}
{%- for message in messages %}
{%- if (message.role == "user") or (message.role == "system" and not loop.first) %}
{{- '<|im_start|>' + message.role + '\n' + message.content + '<|im_end|>\n' }}
{%- endif %}
{%- endfor %}
{%- if add_generation_prompt %}
{{- '<|im_start|>assistant\n' }}
{%- endif %}"#;

    #[test]
    fn chat_render_matches_transformers_shape() {
        let mut env = minijinja::Environment::new();
        env.add_template("t", QWENISH).unwrap();
        let body = serde_json::json!({
            "messages": [
                {"role": "system", "content": "You are terse."},
                {"role": "user", "content": "hello"}
            ]
        });
        let ctx = minijinja::Value::from_serialize(serde_json::json!({
            "messages": body["messages"],
            "add_generation_prompt": true,
        }));
        let out = env.get_template("t").unwrap().render(ctx).unwrap();
        assert_eq!(
            out,
            "<|im_start|>system\nYou are terse.<|im_end|>\n\
             <|im_start|>user\nhello<|im_end|>\n\
             <|im_start|>assistant\n"
        );
    }

    /// jinja2 renders `json.dumps` defaults (space after `,`/`:`) and escapes HTML-sensitive
    /// characters; the engine's `apply_chat_template` does the same, so a mismatch here means
    /// every tool-bearing prefix hashes differently from the KV the engine actually stored.
    #[test]
    fn tojson_matches_jinja2_htmlsafe_json_dumps() {
        let v = minijinja::Value::from_serialize(serde_json::json!({
            "type": "function",
            "html": "<x>",
            "quote": "it's",
            "zh": "你好",
            "n": 1,
            "list": [true, null],
        }));
        assert_eq!(
            py_json_dumps(&v),
            r#"{"type": "function", "html": "\u003cx\u003e", "quote": "it\u0027s", "zh": "\u4f60\u597d", "n": 1, "list": [true, null]}"#
        );
    }

    const QWEN3ISH: &str = r#"{%- if tools %}{{- 'TOOLS:' }}{%- for tool in tools %}{{- '\n' + (tool|tojson) }}{%- endfor %}{{- '\n' }}{%- endif %}{%- for m in messages %}{%- if m.content is string %}{{- '[' + m.role + ']' }}{%- if not (m.content.startswith('<tool_response>') and m.content.endswith('</tool_response>')) %}{{- m.content }}{%- endif %}{{- '\n' }}{%- endif %}{%- endfor %}"#;

    /// The Qwen3 (and DeepSeek) templates combine `| tojson` with `.startswith/.endswith`;
    /// minijinja has neither, which used to make every tool-bearing chat body unhashable.
    #[test]
    fn qwen3_style_template_renders_tools_and_skips_tool_responses() {
        let env = chat_env(QWEN3ISH).unwrap();
        let ctx = minijinja::Value::from_serialize(serde_json::json!({
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "tool", "content": "<tool_response>18C</tool_response>"},
                {"role": "tool", "content": "plain tool text"},
            ],
            "tools": [{"type": "function", "function": {"name": "get_weather"}}],
        }));
        let out = env.get_template("chat").unwrap().render(ctx).unwrap();
        assert_eq!(
            out,
            "TOOLS:\n{\"type\": \"function\", \"function\": {\"name\": \"get_weather\"}}\n\
             [system]sys\n[tool]\n[tool]plain tool text\n"
        );
    }

    /// An unmodelled method must fail loudly: the operator sees why a model's prefix signal
    /// disappeared instead of a silent `no_signal` fallback.
    #[test]
    fn unsupported_string_method_names_itself() {
        let env = chat_env("{{ m.content.frobnicate() }}").unwrap();
        let ctx = minijinja::Value::from_serialize(serde_json::json!({
            "m": {"content": "x"},
        }));
        let err = env
            .get_template("chat")
            .unwrap()
            .render(ctx)
            .unwrap_err()
            .to_string();
        assert!(err.contains("frobnicate"), "{err}");
    }

    #[test]
    fn no_env_dir_yields_none() {
        let h = PromptHasher {
            dir: None,
            cache: DashMap::new(),
            templates: DashMap::new(),
            block_size: 16,
            model_block_sizes: DashMap::new(),
            model_tokenizer_modes: DashMap::new(),
            seg_token_cache: DashMap::new(),
            seg_cache_cap: DEFAULT_SEG_TOKEN_CACHE_CAP,
            seg_cache_hits: AtomicU64::new(0),
            seg_cache_misses: AtomicU64::new(0),
        };
        assert!(h.prompt_hashes("m", Some("org/model"), "hello").is_none());
        assert!(h
            .chat_hashes("m", None, &serde_json::json!({"messages": []}))
            .is_none());
    }

    #[test]
    fn deepseek_v41_bos_token_and_thinking_kwargs_align_render() {
        let cached = build_cached_template(
            DEEPSEEK_V41_FALLBACK_TEMPLATE.to_string(),
            Some("<｜begin▁of▁sentence｜>".to_string()),
            Some("<｜end▁of▁sentence｜>".to_string()),
            None,
            None,
        )
        .expect("compile deepseek_v41 template");

        // Default chat mode (`thinking` omitted) matches `DeepSeek-V4.1/encoding/encoding.py`
        // and `xengine` `xe-tokenizer`: `<｜System｜>` + multi-turn `<｜Assistant｜></think>...<｜end▁of▁sentence｜>`.
        let body_multi = serde_json::json!({
            "messages": [
                {"role": "system", "content": "SYS"},
                {"role": "user", "content": "U1"},
                {"role": "assistant", "content": "A1"},
                {"role": "user", "content": "U2"}
            ]
        });
        let ctx_multi = build_chat_render_context(&cached, &body_multi).unwrap();
        let out_multi = cached
            .env
            .get_template("chat")
            .unwrap()
            .render(ctx_multi)
            .unwrap();
        assert_eq!(
            out_multi,
            "<｜begin▁of▁sentence｜><｜System｜>SYS<｜User｜>U1<｜Assistant｜></think>A1<｜end▁of▁sentence｜><｜User｜>U2<｜Assistant｜></think>"
        );

        // Explicit `chat_template_kwargs: {"thinking": true}` opens `<think>`, while
        // `{"thinking": false}` closes `</think>` — preserving exact `<｜System｜>` prefix parity.
        let body_think = serde_json::json!({
            "messages": [
                {"role": "system", "content": "You are a helpful assistant."},
                {"role": "user", "content": "13*17?"}
            ],
            "chat_template_kwargs": {"thinking": true}
        });
        let ctx_think = build_chat_render_context(&cached, &body_think).unwrap();
        let out_think = cached
            .env
            .get_template("chat")
            .unwrap()
            .render(ctx_think)
            .unwrap();
        assert_eq!(
            out_think,
            "<｜begin▁of▁sentence｜><｜System｜>You are a helpful assistant.<｜User｜>13*17?<｜Assistant｜><think>"
        );

        let body_no_think = serde_json::json!({
            "messages": [
                {"role": "system", "content": "You are a helpful assistant."},
                {"role": "user", "content": "13*17?"}
            ],
            "chat_template_kwargs": {"thinking": false}
        });
        let ctx_no_think = build_chat_render_context(&cached, &body_no_think).unwrap();
        let out_no_think = cached
            .env
            .get_template("chat")
            .unwrap()
            .render(ctx_no_think)
            .unwrap();
        assert_eq!(
            out_no_think,
            "<｜begin▁of▁sentence｜><｜System｜>You are a helpful assistant.<｜User｜>13*17?<｜Assistant｜></think>"
        );

        // AddedToken object extraction (`{"content": "..."}`) matches string form.
        let cfg = serde_json::json!({
            "bos_token": {"__type": "AddedToken", "content": "<｜begin▁of▁sentence｜>"},
            "eos_token": "<｜end▁of▁sentence｜>"
        });
        assert_eq!(
            extract_special_token(&cfg, "bos_token").as_deref(),
            Some("<｜begin▁of▁sentence｜>")
        );
        assert_eq!(
            extract_special_token(&cfg, "eos_token").as_deref(),
            Some("<｜end▁of▁sentence｜>")
        );
    }

    #[test]
    fn per_model_block_size_adjusts_hash_granularity() {
        let h = PromptHasher::from_env();
        let ids: Vec<u32> = (0..128).collect();
        // Default 16 tokens/block -> 8 blocks
        assert_eq!(h.block_size_for("deepseek-v3"), 16);
        assert_eq!(h.hashes_from_ids_for_model("deepseek-v3", &ids).len(), 8);

        // Configure 64 tokens/block (MLA / TokenSpeed prefix_granularity) -> 2 blocks
        h.set_model_block_size("deepseek-v3", 64);
        assert_eq!(h.block_size_for("deepseek-v3"), 64);
        assert_eq!(h.hashes_from_ids_for_model("deepseek-v3", &ids).len(), 2);

        h.clear_model_block_size("deepseek-v3");
        assert_eq!(h.block_size_for("deepseek-v3"), 16);
    }

    #[test]
    fn segmented_chat_tokenize_cache_is_bit_exact_and_hits_shared_turns() {
        let tk_json = br#"{
            "version": "1.0",
            "truncation": null,
            "padding": null,
            "added_tokens": [
                {"id": 10, "content": "<|im_start|>", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
                {"id": 11, "content": "<|im_end|>", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true}
            ],
            "normalizer": null,
            "pre_tokenizer": {"type": "Whitespace"},
            "post_processor": null,
            "decoder": null,
            "model": {
                "type": "WordLevel",
                "vocab": {"<unk>": 0, "system": 1, "user": 2, "assistant": 3, "hello": 4, "world": 5, "long_prefix_token": 6, "follow": 7},
                "unk_token": "<unk>"
            }
        }"#;
        let tk = Tokenizer::from_bytes(tk_json).unwrap();
        let tpl = "{% for m in messages %}<|im_start|>{{ m.role }} {{ m.content }}<|im_end|>{% endfor %}<|im_start|>assistant";
        let h = PromptHasher::from_env();
        h.seed_for_test_with_tokens("qwen-agent", tk.clone(), tpl, None, Some("<|im_end|>"));

        let turn1 = serde_json::json!({
            "messages": [
                {"role": "system", "content": "long_prefix_token long_prefix_token long_prefix_token"},
                {"role": "user", "content": "hello world hello world"}
            ]
        });
        let ids1 = h.chat_ids("qwen-agent", None, &turn1).unwrap();
        let misses_after_t1 = h.seg_cache_misses();
        assert!(misses_after_t1 >= 2);

        // Turn 2 appends a new user message while reusing system + turn1 user segments.
        let turn2 = serde_json::json!({
            "messages": [
                {"role": "system", "content": "long_prefix_token long_prefix_token long_prefix_token"},
                {"role": "user", "content": "hello world hello world"},
                {"role": "assistant", "content": "hello world"},
                {"role": "user", "content": "follow follow follow"}
            ]
        });
        let ids2 = h.chat_ids("qwen-agent", None, &turn2).unwrap();
        assert!(
            h.seg_cache_hits() >= 2,
            "expected shared turns to hit seg_token_cache"
        );

        // Verify 100% bit-exact parity with direct uncached tokenization.
        let cached_tpl = h.chat_template_for("qwen-agent", None).unwrap();
        let ctx2 = build_chat_render_context(&cached_tpl, &turn2).unwrap();
        let rendered2 = cached_tpl
            .env
            .get_template("chat")
            .unwrap()
            .render(ctx2)
            .unwrap();
        let raw_ids2 = tk
            .encode(rendered2.as_str(), false)
            .unwrap()
            .get_ids()
            .to_vec();
        assert_eq!(ids2, raw_ids2);
        assert!(ids2.len() > ids1.len());
    }
}
