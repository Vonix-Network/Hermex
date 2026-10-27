//! Proposal, selection, reflection, and distillation prompts.
//!
//! INV edits the framework-invariant components (system prompt, guardrails,
//! memory, tool guidance). DOM edits the domain-specific ones (subagents,
//! skills, scripts, plugins). Aggregate sees both. The surface inventory — the
//! allowed paths, the always-on cap, and the trigger line — is rendered from
//! the [`SurfaceSpec`] so the model cannot invent a path.

mod text;

use crate::component::ComponentTree;
use crate::surface::SurfaceSpec;
use crate::ComponentId;
use thiserror::Error;

/// Benchmark-shaped slots the shared prompts interpolate.
///
/// This is the Rust form of `BenchPrompts`. Measurement words (`benchmark`,
/// `evaluation`, `grader`, `rubric`, `score`) are rejected: the prompt must
/// describe the work, not how it is scored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchPrompts {
    pub work: String,
    pub domain_word: String,
    pub inv_levers: String,
    pub dom_levers: String,
    pub yardstick: String,
    pub deliverable_word: String,
    pub domain_guidance: String,
    pub selection_checks: String,
    pub selection_lead: String,
    /// `full` includes the conformance block. `value_only` swaps it for the
    /// values tail. Any other non-empty value includes both, matching the
    /// reference.
    pub selection_conformance: String,
    /// `adapt` (default) or `tts`.
    pub prompt_pack: String,
}

impl BenchPrompts {
    pub fn new(work: impl Into<String>) -> Self {
        Self {
            work: work.into(),
            domain_word: "domain".into(),
            inv_levers: String::new(),
            dom_levers: String::new(),
            yardstick: String::new(),
            deliverable_word: "deliverable".into(),
            domain_guidance: String::new(),
            selection_checks: String::new(),
            selection_lead: String::new(),
            selection_conformance: "full".into(),
            prompt_pack: "adapt".into(),
        }
    }
}

/// One model call: a system prompt, a user mission, and a ledger label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposeJob {
    pub system: String,
    pub user: String,
    pub label: String,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PromptError {
    #[error("unknown proposal dimension {0:?}; expected INV or DOM")]
    UnknownDimension(String),
    #[error("k must be at least 1")]
    InvalidWidth,
    #[error("candidate index {index} is outside 1..={k}")]
    IndexOutOfRange { index: usize, k: usize },
    #[error("unknown pool_kind {0:?}; expected 'mixed' or 'finals'")]
    UnknownPool(String),
    #[error("prompt pack must be 'adapt' or 'tts', got {0:?}")]
    BadPack(String),
    #[error("BenchPrompts.{field} must describe the work, not its measurement (found {word:?})")]
    ForbiddenWord { field: String, word: String },
}

#[derive(Clone, Copy)]
enum SurfaceKind {
    Opencode,
    Codex,
}

/// The job for one INV or DOM candidate.
///
/// `dimension` is `INV` / `invariant` or `DOM` / `domain`. `k` is the width and
/// `index` is the 1-based candidate number.
pub fn propose(
    bench_prompts: &BenchPrompts,
    dimension: &str,
    surface: &SurfaceSpec,
    k: usize,
    index: usize,
) -> Result<ProposeJob, PromptError> {
    check_prompts(bench_prompts)?;
    check_width(k, index)?;
    let dim = normalize_dim(dimension)?;
    let kind = surface_kind(surface);
    let user = if bench_prompts.prompt_pack == "tts" {
        tts_propose(bench_prompts, dim, kind, surface, k, index)
    } else {
        adapt_propose(bench_prompts, dim, kind, surface, k, index)
    };
    Ok(job(indexed_label(dim, k, index), text::SYSTEM_EDIT, user))
}

/// Compose one harness from the base evidence and all `2k` dimension candidates.
pub fn aggregate(
    bench_prompts: &BenchPrompts,
    surface: &SurfaceSpec,
    k: usize,
    index: usize,
) -> Result<ProposeJob, PromptError> {
    check_prompts(bench_prompts)?;
    check_width(k, index)?;
    let kind = surface_kind(surface);
    let user = if bench_prompts.prompt_pack == "tts" {
        tts_aggregate(bench_prompts, kind, surface, k, index)
    } else {
        adapt_aggregate(bench_prompts, kind, surface, k, index)
    };
    Ok(job(indexed_label("AGG", k, index), text::SYSTEM_EDIT, user))
}

/// Blind selection over `n` candidate artifacts.
///
/// `pool_kind` is `mixed` (base runs are in the pool) or `finals`.
/// `assets_note` is appended to the candidate listing; pass `""` when there is
/// nothing extra to name.
pub fn select(
    bench_prompts: &BenchPrompts,
    n: usize,
    pool_kind: &str,
    assets_note: &str,
) -> Result<ProposeJob, PromptError> {
    check_prompts(bench_prompts)?;
    let pool = match pool_kind {
        "mixed" => text::POOL_MIXED_SELECT,
        "finals" => text::POOL_FINALS_SELECT,
        other => return Err(PromptError::UnknownPool(other.to_string())),
    };
    let user = if bench_prompts.prompt_pack == "tts" {
        tts_select(bench_prompts, n, pool, assets_note)
    } else {
        adapt_select(bench_prompts, n, pool, assets_note)
    };
    Ok(job(
        format!("select.{pool_kind}.{n}"),
        text::SYSTEM_SELECT,
        user,
    ))
}

/// Adoption reflection: the distillation prompt plus what was actually adopted.
pub fn reflect(
    bench_prompts: &BenchPrompts,
    chosen_label: &str,
    why: &str,
) -> Result<ProposeJob, PromptError> {
    check_prompts(bench_prompts)?;
    let happened = format!(
        "# WHAT HAPPENED\n\nHarness {chosen_label} was adopted. The selection reasoning was:\n\n{why}\n\ncontext/adoption.json maps any anonymous IDs in that reasoning to rollout labels. Compare context/harness/ with context/base_harness/ and the candidates in context/pool/. Read the decisions and execution contrasts before writing."
    );
    let user = join_parts([lesson_body(bench_prompts), happened]);
    Ok(job("reflect".to_string(), text::SYSTEM_LESSON, user))
}

/// Lesson distillation for the improvement library.
///
/// This is the reference `experience` prompt: one row per edit, then at most
/// one transferable lesson, or `NO_ENTRY`.
pub fn distil(bench_prompts: &BenchPrompts) -> Result<ProposeJob, PromptError> {
    check_prompts(bench_prompts)?;
    Ok(job(
        "distil".to_string(),
        text::SYSTEM_LESSON,
        lesson_body(bench_prompts),
    ))
}

/// Allowed paths, the always-on cap, and the trigger-line format.
///
/// Authoring prompts append this block. It is generated from `surface`, so a
/// renamed path or a different cap shows up without editing the prose.
pub fn surface_inventory(surface: &SurfaceSpec) -> String {
    let mut out = String::from("# SURFACE INVENTORY\n\n");
    out.push_str(
        "Allowed paths. Anything else is off the surface and rejects the whole proposal:\n",
    );
    for path in surface.always_on {
        let (id, label) = match surface.component_for(path) {
            Some(id) => (id.as_str(), id.label()),
            None => ("always_on", "?"),
        };
        out.push_str(&format!("- `{path}` — {id} ({label}), always on\n"));
    }
    out.push_str(&format!(
        "- `{}/<name>/SKILL.md` — skills (c6), on demand\n",
        surface.skill_dir
    ));
    out.push_str(&format!(
        "- `{}/<name>/AGENT.md` — subagents (c5), on demand\n",
        surface.subagent_dir
    ));
    out.push_str(&format!(
        "- `{}/<name>.py` — scripts (c7), on demand\n",
        surface.script_dir
    ));
    if let Some(dir) = surface.plugin_dir {
        out.push_str(&format!("- `{dir}/<name>.ts` — plugins (c8), on demand\n"));
    }
    out.push_str(&format!(
        "\nAlways-on cap: {} characters. {}\n",
        surface.always_on_max, surface.always_on_cap_reason
    ));
    out.push_str(&format!(
        "Trigger-line format: {}\n",
        surface.trigger_line.trim_end()
    ));
    out
}

/// One-line census of the components actually present in `tree`.
///
/// Port of `library._inventory`: counts skills, sub-agents, scripts, and
/// plugins, then the always-on character count. An empty on-demand set is
/// reported as `always-on edits only`.
pub fn inventory(surface: &SurfaceSpec, tree: &ComponentTree) -> String {
    let mut census = Census::default();
    let prefixes = Prefixes {
        skill: format!("{}/", surface.skill_dir),
        sub: format!("{}/", surface.subagent_dir),
        script: format!("{}/", surface.script_dir),
        plugin: surface.plugin_dir.map(|dir| format!("{dir}/")),
    };
    for id in ComponentId::all() {
        let Some(components) = tree.get(id) else {
            continue;
        };
        for component in components {
            census.tally(&component.path, &prefixes);
        }
    }
    let mut bits = Vec::new();
    for (count, name) in [
        (census.skills, "skills"),
        (census.sub_agents, "sub_agents"),
        (census.scripts, "scripts"),
        (census.plugins, "plugins"),
    ] {
        if count > 0 {
            bits.push(format!("{count} {name}"));
        }
    }
    let listed = if bits.is_empty() {
        "always-on edits only".to_string()
    } else {
        bits.join(", ")
    };
    format!(
        "{listed}; {} always-on chars",
        with_commas(tree.always_on_len())
    )
}

#[derive(Default)]
struct Census {
    skills: usize,
    sub_agents: usize,
    scripts: usize,
    plugins: usize,
}

struct Prefixes {
    skill: String,
    sub: String,
    script: String,
    plugin: Option<String>,
}

impl Census {
    fn tally(&mut self, rel: &str, prefixes: &Prefixes) {
        if rel.starts_with(&prefixes.skill) && rel.ends_with("SKILL.md") {
            self.skills += 1;
        } else if rel.starts_with(&prefixes.sub) {
            self.sub_agents += 1;
        } else if rel.starts_with(&prefixes.script) {
            self.scripts += 1;
        } else if let Some(prefix) = &prefixes.plugin {
            if rel.starts_with(prefix) {
                self.plugins += 1;
            }
        }
    }
}

fn adapt_propose(
    bp: &BenchPrompts,
    dim: &str,
    kind: SurfaceKind,
    surface: &SurfaceSpec,
    k: usize,
    index: usize,
) -> String {
    join_parts([
        "You are adapting an autonomous agent's harness.".to_string(),
        work(bp),
        lens(bp),
        dimension_block("adapt", dim, kind, bp),
        scope_block(dim),
        generalize("adapt", bp),
        how_to_decide(k, index),
        yardstick(bp),
        text::ANSWER_FREE.to_string(),
        text::EVIDENCE_BOUNDARY.to_string(),
        surface_md(kind).to_string(),
        surface_inventory(surface),
        text::REPLY_CONTRACT.to_string(),
    ])
}

fn tts_propose(
    bp: &BenchPrompts,
    dim: &str,
    kind: SurfaceKind,
    surface: &SurfaceSpec,
    k: usize,
    index: usize,
) -> String {
    let role = if dim == "INV" { "INVARIANT" } else { "DOMAIN" };
    let opening = format!(
        "You are the {role} harness editor for one task in this {}. You have the CURRENT real task, FULL rollouts of it under the current (base) harness, the current harness files, and this area's library of what was adopted for earlier tasks.",
        bp.domain_word.trim()
    );
    join_parts([
        opening,
        work(bp),
        lens(bp),
        dimension_block("tts", dim, kind, bp),
        scope_block(dim),
        generalize("tts", bp),
        text::TTS_HOW.to_string(),
        tts_where(k, index),
        yardstick(bp),
        text::ANSWER_FREE.to_string(),
        text::EVIDENCE_BOUNDARY.to_string(),
        tts_surface(kind),
        surface_inventory(surface),
        text::REPLY_CONTRACT.to_string(),
    ])
}

fn adapt_aggregate(
    bp: &BenchPrompts,
    kind: SurfaceKind,
    surface: &SurfaceSpec,
    k: usize,
    index: usize,
) -> String {
    let n = 2 * k;
    let rolls = if k > 1 { "s" } else { "" };
    let be = if k > 1 { "s are" } else { " is" };
    let fail_n = std::cmp::max(k.saturating_sub(1), 2);
    let parallel = if k > 1 {
        format!(
            "You are aggregator {index} of {k}, one of {k} aggregators composing a final from this same evidence in parallel, and you will not see the others. Do not aim for the consensus answer -- commit to the harness you can defend."
        )
    } else {
        String::new()
    };
    let have = format!(
        "# WHAT YOU HAVE\n\n{k} rollout{rolls} under the unmodified harness, and {n} candidate harnesses -- {k} on the INV dimension (how the agent works) and {k} on the DOM dimension (what a practitioner knows). Each candidate was rolled out ONCE and you have that rollout.\n\nThe candidates were sampled separately but share the same task, evidence and likely model biases. Agreement is support, not independent proof; contradiction is a reason to inspect the trajectories, not to vote."
    );
    let weigh = format!(
        "# HOW TO WEIGH THE EVIDENCE\n\nThe {k} base rollout{be} draws from ONE distribution -- read them as a set, not as {k} separate stories.\n\n- A failure that repeats across the base set is a real property of the base harness and the strongest thing you can act on. A defect in 1/{k} is noise, and an edit aimed at it is overfitting to one sample.\n- Each candidate has ONE rollout, so a single good or bad outcome is weak evidence either way. An edit earns its place when a SPECIFIC MOMENT in a trajectory shows the mechanism -- 'this looks like good practice' is not evidence; name the moment.\n- Judge the downside as heavily as the upside. The costliest failure on this work is a run that produces nothing; an edit that helps one rollout and risks emptiness elsewhere is a bad edit.\n- IF ANY ROLLOUT ASSOCIATED WITH AN EDIT PRODUCED NOTHING, say so explicitly in your notes and treat that edit as UNSAFE unless the rest of the evidence is overwhelming. Never merge an edit from a non-delivering rollout without stating why."
    );
    let job_text = format!(
        "# YOUR JOB\n\nCompose ONE harness. All of these are valid, judged only on what the rollouts support:\n- MERGE across candidates -- the expected outcome when an INV edit and a DOM edit each earn their place. Resolve the overlaps rather than concatenating.\n- ADOPT ONE WHOLESALE if a single candidate is simply the best state.\n- KEEP_BASE.\n\n{}",
        text::KEEP_BASE
    );
    let notes = format!(
        "# NOTES FORMAT\n\nIn your single notes field, one line per decision, in this exact shape:\n\n    kept|revised|dropped -> <which edit> -> <the trajectory moment or base-set pattern that decided it, with counts where sets are involved, e.g. 'failed in {fail_n}/{k} base rollouts'>\n\nA decision without evidence attached is a decision the next reader cannot audit."
    );
    join_parts([
        "You are composing THE final harness for one piece of work. What you emit is what gets ADOPTED: it runs on this task, and if selected it enters this area's library where later tasks read it. Every rule that bound the candidate proposers binds you -- you are the last gate, and merging an edit launders it.".to_string(),
        work(bp),
        lens(bp),
        have,
        weigh,
        job_text,
        parallel,
        agg_scope(),
        yardstick(bp),
        text::ANSWER_FREE.to_string(),
        text::EVIDENCE_BOUNDARY.to_string(),
        surface_md(kind).to_string(),
        surface_inventory(surface),
        notes,
        text::REPLY_CONTRACT.to_string(),
    ])
}

fn tts_aggregate(
    bp: &BenchPrompts,
    kind: SurfaceKind,
    surface: &SurfaceSpec,
    k: usize,
    index: usize,
) -> String {
    let n = 2 * k;
    let rolls = if k > 1 { "s" } else { "" };
    let parallel = if k > 1 {
        format!(
            "You are synthesizer {index} of {k}, one of {k} synthesizers composing a final from this same evidence in parallel, and you will not see the others. Do not aim for the consensus answer -- commit to the harness you can defend."
        )
    } else {
        String::new()
    };
    let have = format!(
        "# WHAT YOU HAVE\n\n{k} rollout{rolls} of this task under the unmodified (base) harness, and {n} dimension-scoped candidate harnesses built on that same base -- {k} on the INVARIANT dimension (tool and procedure machinery) and {k} on the DOMAIN dimension (what a professional in this field knows). Each candidate was rolled out ONCE and you have that rollout. All of it is in your workspace:\n\n    context/task.md               the real task\n    context/harness/              the base harness files, and the tree you edit\n    context/rollouts/<label>.md   FULL trajectories, untruncated\n    context/deliverables/         what each base rollout actually PRODUCED, one entry per rollout\n    context/pool/<label>/         one per candidate: `harness/` (its files), `rollout.md` and `produced.md` (what its rollout delivered)\n    context/library/              earlier tasks' adopted harnesses (browse INDEX.md)\n\nOpen what each side PRODUCED, not only its trajectory: judging an edit without reading its product is guessing."
    );
    let job_text = format!(
        "# YOUR JOB\n\n1. Judge each candidate edit from the evidence: did its rollout show it helped, hurt, or did nothing versus the base rollouts? The task's user request is the yardstick -- completeness against what was asked counts as much as correctness of what was produced. An edit whose skill was never loaded or whose rule was ignored changed nothing, whatever it says on paper.\n2. Synthesize ONE final harness containing only what the evidence supports: merge the good parts of both dimensions, resolve overlaps rather than concatenating, keep always-on text tiny, and keep every retained skill's trigger line narrow. Adopting a single candidate wholesale is valid when it is simply the best state.\n\nKEEPING THE BASE UNCHANGED IS A VALID OUTCOME -- if no candidate demonstrably improved on base, leave the tree as it is and say KEEP_BASE in your notes. {}",
        text::KEEP_BASE
    );
    join_parts([
        "You are the integration judge and synthesizer. What you emit is what gets ADOPTED: it runs on this task, and if selected it enters this area's library where later tasks read it. Every rule that bound the candidate proposers binds you -- merging an edit does not launder it.".to_string(),
        work(bp),
        lens(bp),
        have,
        job_text,
        parallel,
        agg_scope(),
        yardstick(bp),
        text::ANSWER_FREE.to_string(),
        text::EVIDENCE_BOUNDARY.to_string(),
        tts_surface(kind),
        surface_inventory(surface),
        "# NOTES FORMAT\n\nIn your single notes field, one line per decision:\n\n    kept|revised|dropped -> <which edit> -> <the evidence: what the trajectories showed, with counts where sets are involved>\n\nA decision without evidence attached is a decision the next reader cannot audit.".to_string(),
        text::REPLY_CONTRACT.to_string(),
    ])
}

fn adapt_select(bp: &BenchPrompts, n: usize, pool: &str, assets_note: &str) -> String {
    let lead = {
        let lead = bp.selection_lead.trim();
        if lead.is_empty() {
            String::new()
        } else {
            format!("0. {lead}\n\n")
        }
    };
    let conformance = if bp.selection_conformance == "value_only" {
        ""
    } else {
        text::CONFORMANCE_BLOCK
    };
    let value_tail = if bp.selection_conformance == "full" {
        ""
    } else {
        text::VALUE_TAIL
    };
    let word = bp.deliverable_word.trim();
    let looking = format!(
        "# WHAT YOU ARE LOOKING AT\n\n    context/task.md              the request, verbatim\n    context/source/             the material the work was done from\n    context/candidates/<id>.md  what that run PRODUCED -- the {word}, rendered\n{assets_note}\nYou are choosing between ARTIFACTS. You are not told how any of them was produced and you cannot see the runs that made them, so judge each one on what it is, against the request and the source -- never on how impressive or thorough it sounds."
    );
    let decide = format!(
        "# HOW TO DECIDE, IN THIS ORDER\n\n{lead}1. DELIVERY. Is every {word} named by the instructions present, at the requested path, in the requested form, with every named part?\n\n{conformance}3. FIDELITY. CHECK THE CLAIMS AGAINST `context/source/`, which holds the material the work was done from. Open it and verify the facts, data, names, figures and constraints a candidate asserts -- do not take its word for them, and do not settle for whether it sounds authoritative. Reject invented specifics. Where candidates disagree, the source decides it; where the source is silent, prefer the candidate that says so over the one that fills the gap confidently.\n\n4. INTERNAL CONSISTENCY. Does the artifact agree with itself? Totals that match their rows, figures that agree between a summary and the table it summarises, cross-references that resolve, counts that match the number of items actually present. A number that contradicts another number in the same artifact is a defect even when you cannot tell which one is wrong.\n\n5. OPERATIONAL FITNESS. Is this the right kind of artifact, and can the intended person or system actually use, run, open, import or act on it without reconstructing missing work? Judge this as the requester's downstream consumer, not as a reviewer wanting to be convinced -- an addition that helps a human read the file but breaks an importer is a cost, not a benefit.\n\n6. FINISH. No placeholders, TODOs, unresolved notes, broken references, empty required fields, visibly incomplete sections, or content that does not match its declared format. A renderer-truncation marker inserted for this comparison is not a defect in the original artifact; judge only what is actually visible.\n\n{value_tail}Length and polish are not merits in themselves. A shorter, correct, complete, exactly-shaped answer beats a longer one with a gap or an embellishment."
    );
    join_parts([
        format!(
            "You are choosing which of {n} candidate answers should be delivered to the person who asked for this work."
        ),
        work(bp),
        lens(bp),
        pool.to_string(),
        looking,
        decide,
        checks(bp),
        text::ANSWER_FREE_SELECT.to_string(),
        text::EVIDENCE_BOUNDARY_SELECT.to_string(),
        text::SELECT_OUTPUT.to_string(),
    ])
}

fn tts_select(bp: &BenchPrompts, n: usize, pool: &str, assets_note: &str) -> String {
    let word = bp.deliverable_word.trim();
    let looking = format!(
        "# WHAT YOU ARE LOOKING AT\n\nEach candidate is what one agent run produced for the SAME task, in full.\n\n    context/task.md              the request, verbatim\n    context/source/             the material the work was done from\n    context/candidates/<id>.md  what that run PRODUCED -- the {word}, rendered\n{assets_note}\nYou are choosing between ARTIFACTS. You are not told how any of them was produced and you cannot see the runs that made them, so judge each one on what it is, against the request and the source -- never on how impressive or thorough it sounds."
    );
    let decide = format!(
        "# HOW TO DECIDE, IN THIS ORDER\n\n1. COVERAGE. Is every {word} the instructions name present, and does each contain every section, field, value or analysis they ask for? Count what the request explicitly asks to be produced, computed, stated or explained, and prefer the candidate that answers the most of those points.\n\n2. CORRECTNESS. Are the values internally consistent -- totals matching their components, figures agreeing between files, counts matching what the source actually contains? Where candidates disagree on a number, check `context/source/` and prefer the one whose derivation the material supports. Reject invented specifics; where the source is silent, a candidate that says so is safer than one that fills the gap confidently.\n\n3. FIDELITY. Required formats, file names and structure, and no placeholder, TODO, unresolved note, broken reference or empty required field. A renderer-truncation marker inserted for this comparison is not a defect in the original artifact; judge only what is actually visible.\n\nLength and polish are not merits in themselves. The candidates are independent attempts of differing quality, better than each other in different respects, and it is entirely possible that the plainest one is the best answer. Pick the best available answer, not the most elaborate one."
    );
    join_parts([
        format!(
            "You are choosing which of {n} candidate ANSWERS to a workplace task should be delivered to the person who asked for this work."
        ),
        work(bp),
        pool.to_string(),
        looking,
        decide,
        text::ANSWER_FREE_SELECT.to_string(),
        text::EVIDENCE_BOUNDARY_SELECT.to_string(),
        text::SELECT_OUTPUT_TTS.to_string(),
    ])
}

fn lesson_body(bp: &BenchPrompts) -> String {
    join_parts([
        work(bp),
        lens(bp),
        text::EXPERIENCE.to_string(),
        text::ANSWER_FREE.to_string(),
        text::EVIDENCE_BOUNDARY.to_string(),
    ])
}

fn dimension_block(pack: &str, dim: &str, kind: SurfaceKind, bp: &BenchPrompts) -> String {
    let tts = pack == "tts";
    let (template, token, replacement, levers) = if dim == "INV" {
        let template = if tts {
            text::TTS_INV
        } else {
            text::INV_TEMPLATE
        };
        let lever = match kind {
            SurfaceKind::Opencode => text::OPENCODE_LOOP_LEVER,
            SurfaceKind::Codex => text::CODEX_LOOP_LEVER,
        };
        (template, "__LOOP_LEVER__", lever, bp.inv_levers.trim())
    } else {
        let template = if tts {
            text::TTS_DOM
        } else {
            text::DOM_TEMPLATE
        };
        let trigger = match kind {
            SurfaceKind::Opencode => text::OPENCODE_TRIGGER,
            SurfaceKind::Codex => text::CODEX_TRIGGER,
        };
        (
            template,
            "__TRIGGER_SENTENCE__",
            trigger,
            bp.dom_levers.trim(),
        )
    };
    let replaced = template.replace(token, replacement);
    fill(
        &replaced,
        &[
            ("deliverable", bp.deliverable_word.trim()),
            ("domain", bp.domain_word.trim()),
            ("levers", levers),
        ],
    )
}

fn scope_block(dim: &str) -> String {
    if dim == "INV" {
        format!(
            "# COMPONENTS IN SCOPE (INV)\n\nINV targets the framework-invariant components.\n{}",
            text::INV_SCOPE_LINE
        )
    } else {
        format!(
            "# COMPONENTS IN SCOPE (DOM)\n\nDOM targets the domain-specific components.\n{}",
            text::DOM_SCOPE_LINE
        )
    }
}

fn agg_scope() -> String {
    format!("{}\n\n{}", scope_block("INV"), scope_block("DOM"))
}

fn generalize(pack: &str, bp: &BenchPrompts) -> String {
    let template = if pack == "tts" {
        text::TTS_GENERALIZE
    } else {
        text::GENERALIZE
    };
    let upper = bp.domain_word.trim().to_uppercase();
    fill(
        template,
        &[
            ("domain_word", bp.domain_word.trim()),
            ("DOMAIN_WORD_UPPER", &upper),
        ],
    )
}

fn how_to_decide(k: usize, index: usize) -> String {
    let mut lines = vec![
        "# HOW TO DECIDE WHAT TO CHANGE".to_string(),
        "Every edit must trace to a moment in a trajectory. For each one ask: which run did what, and would this text have changed it? If you cannot name the moment, the edit is speculation and costs context for nothing. Prefer, in order:".to_string(),
        "  1. a DIVERGENCE -- the runs disagreed, so the agent can already do it and just needs telling. This is the cheapest win.".to_string(),
        "  2. a repeated concrete failure -- the same error or omission in every run.".to_string(),
        "  3. a risk visible in a trajectory but not yet realised.".to_string(),
        "Do not fix what the runs already got right, and do not restate what the harness already says clearly; duplicated instruction dilutes the rest.".to_string(),
    ];
    if k > 1 {
        lines.push(format!(
            "You are candidate {index} of {k} on this dimension, drawn independently from the same evidence."
        ));
    }
    lines.push(text::HEDGE.to_string());
    lines.join("\n")
}

fn tts_where(k: usize, index: usize) -> String {
    if k > 1 {
        format!(
            "You are candidate {index} of {k} on this dimension, drawn independently from the same evidence and never shown the others. {}",
            text::HEDGE
        )
    } else {
        text::HEDGE.to_string()
    }
}

fn work(bp: &BenchPrompts) -> String {
    format!("# THE WORK\n\n{}", bp.work.trim())
}

fn lens(bp: &BenchPrompts) -> String {
    let body = bp.domain_guidance.trim();
    if body.is_empty() {
        String::new()
    } else {
        format!("# DOMAIN AND TASK LENS\n\n{body}")
    }
}

fn yardstick(bp: &BenchPrompts) -> String {
    let body = bp.yardstick.trim();
    if body.is_empty() {
        String::new()
    } else {
        format!("# WHAT GOOD PROCESS LOOKS LIKE HERE\n\n{body}")
    }
}

fn checks(bp: &BenchPrompts) -> String {
    let body = bp.selection_checks.trim();
    if body.is_empty() {
        String::new()
    } else {
        format!("# WHAT CORRECTNESS MEANS FOR THIS WORK\n\n{body}")
    }
}

fn surface_kind(surface: &SurfaceSpec) -> SurfaceKind {
    if surface.name == "codex" {
        SurfaceKind::Codex
    } else {
        SurfaceKind::Opencode
    }
}

fn surface_md(kind: SurfaceKind) -> &'static str {
    match kind {
        SurfaceKind::Opencode => text::SURFACE_OPENCODE,
        SurfaceKind::Codex => text::SURFACE_CODEX,
    }
}

fn tts_surface(kind: SurfaceKind) -> String {
    match kind {
        SurfaceKind::Opencode => join_parts([
            text::TTS_SURFACE_HEAD_OPENCODE.to_string(),
            surface_part(
                text::SURFACE_OPENCODE,
                "THREE RULES THAT DISCARD",
                Some("THE DELIVERABLE'S SHAPE"),
            ),
            surface_part(text::SURFACE_OPENCODE, "# HOW TO MAKE A CHANGE", None),
        ]),
        SurfaceKind::Codex => join_parts([
            text::TTS_SURFACE_HEAD_CODEX.to_string(),
            surface_part(
                text::SURFACE_CODEX,
                "A skill only exists",
                Some("THE DELIVERABLE'S SHAPE"),
            ),
            surface_part(text::SURFACE_CODEX, "# HOW TO MAKE A CHANGE", None),
        ]),
    }
}

fn surface_part(md: &str, start: &str, end: Option<&str>) -> String {
    let Some(i) = md.find(start) else {
        return String::new();
    };
    let rest = &md[i..];
    let sliced = if let Some(end) = end {
        match rest.find(end) {
            Some(j) => &rest[..j],
            None => rest,
        }
    } else {
        rest
    };
    sliced.trim().to_string()
}

fn normalize_dim(dimension: &str) -> Result<&'static str, PromptError> {
    match dimension {
        "INV" | "inv" | "invariant" => Ok("INV"),
        "DOM" | "dom" | "domain" => Ok("DOM"),
        other => Err(PromptError::UnknownDimension(other.to_string())),
    }
}

fn check_width(k: usize, index: usize) -> Result<(), PromptError> {
    if k == 0 {
        return Err(PromptError::InvalidWidth);
    }
    if index == 0 || index > k {
        return Err(PromptError::IndexOutOfRange { index, k });
    }
    Ok(())
}

fn check_prompts(bp: &BenchPrompts) -> Result<(), PromptError> {
    if bp.prompt_pack != "adapt" && bp.prompt_pack != "tts" {
        return Err(PromptError::BadPack(bp.prompt_pack.clone()));
    }
    let fields = [
        ("work", bp.work.as_str()),
        ("inv_levers", bp.inv_levers.as_str()),
        ("dom_levers", bp.dom_levers.as_str()),
        ("yardstick", bp.yardstick.as_str()),
        ("domain_guidance", bp.domain_guidance.as_str()),
        ("selection_checks", bp.selection_checks.as_str()),
    ];
    for (field, value) in fields {
        let lower = value.to_lowercase();
        for word in ["benchmark", "evaluation", "grader", "rubric", "score"] {
            if lower.contains(word) {
                return Err(PromptError::ForbiddenWord {
                    field: field.to_string(),
                    word: word.to_string(),
                });
            }
        }
    }
    Ok(())
}

fn indexed_label(prefix: &str, k: usize, index: usize) -> String {
    if k > 1 {
        format!("{prefix}.{index}-of-{k}")
    } else {
        format!("{prefix}.{index}")
    }
}

fn job(label: String, system: &str, user: String) -> ProposeJob {
    ProposeJob {
        system: system.to_string(),
        user,
        label,
    }
}

fn join_parts<I, S>(parts: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut buf = String::new();
    for part in parts {
        let part = part.as_ref().trim();
        if part.is_empty() {
            continue;
        }
        if !buf.is_empty() {
            buf.push_str("\n\n");
        }
        buf.push_str(part);
    }
    tidy(&buf)
}

fn tidy(text: &str) -> String {
    let mut out = String::new();
    let mut newlines = 0u32;
    for ch in text.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push('\n');
            }
        } else {
            newlines = 0;
            out.push(ch);
        }
    }
    let mut cleaned = out.trim().to_string();
    cleaned.push('\n');
    cleaned
}

fn fill(template: &str, pairs: &[(&str, &str)]) -> String {
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '{' {
            if let Some(rel) = chars[i + 1..].iter().position(|c| *c == '}') {
                let key: String = chars[i + 1..i + 1 + rel].iter().collect();
                if is_placeholder(&key) {
                    if let Some((_, value)) = pairs.iter().find(|(name, _)| *name == key) {
                        out.push_str(value);
                        i += rel + 2;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn is_placeholder(key: &str) -> bool {
    !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn with_commas(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::Component;
    use crate::surface::opencode_like;

    fn sample() -> BenchPrompts {
        let mut bp = BenchPrompts::new("Ship the weekly pack to the client.");
        bp.domain_word = "operations".into();
        bp.deliverable_word = "pack".into();
        bp.domain_guidance = "The reader is an operations lead.".into();
        bp.inv_levers = "Prefer a script for the pack manifest.".into();
        bp.dom_levers = "Name the sections a pack always has.".into();
        bp
    }

    fn scope_after<'a>(prompt: &'a str, header: &str) -> &'a str {
        prompt
            .split_once(header)
            .map(|(_, rest)| rest)
            .unwrap_or(prompt)
    }

    #[test]
    fn inv_prompt_lists_inventory_cap_and_invariant_components() {
        let job = propose(&sample(), "INV", &opencode_like(), 1, 1).unwrap();
        assert_eq!(job.label, "INV.1");
        assert!(job.system.contains("delta"));
        let user = &job.user;
        assert!(user.contains("# SURFACE INVENTORY"), "{user}");
        assert!(user.contains("Always-on cap: 24000"), "{user}");
        assert!(user.contains("When {desc}"), "{user}");
        assert!(user.contains("`systemprompt.md`"));
        assert!(user.contains("`guardrails.md`"));
        assert!(user.contains("`LongTermMEMORY.md`"));
        assert!(user.contains("tool_guidance.md"));
        assert!(user.contains(text::INV_SCOPE_LINE));
        assert!(!user.contains(text::DOM_SCOPE_LINE));
        assert!(user.contains("framework-invariant"));
        assert!(user.contains("YOUR DIMENSION: INV -- how the agent WORKS"));
        assert!(user.contains("Omitted paths are inherited"));
        let scope = scope_after(user, "# COMPONENTS IN SCOPE (INV)");
        for name in ["system_prompt", "guardrails", "memory", "tool_guidance"] {
            assert!(scope.contains(name), "{name} missing from INV scope");
        }
    }

    #[test]
    fn dom_prompt_lists_domain_components_and_not_the_inv_line() {
        let job = propose(&sample(), "domain", &opencode_like(), 1, 1).unwrap();
        assert_eq!(job.label, "DOM.1");
        let user = &job.user;
        assert!(user.contains(text::DOM_SCOPE_LINE));
        assert!(!user.contains(text::INV_SCOPE_LINE));
        assert!(user.contains("domain-specific"));
        assert!(user.contains("YOUR DIMENSION: DOM -- what a PRACTITIONER knows"));
        assert!(user.contains("# SURFACE INVENTORY"));
        assert!(user.contains("Always-on cap: 24000"));
        assert!(user.contains("skills/<name>/SKILL.md"));
        let scope = scope_after(user, "# COMPONENTS IN SCOPE (DOM)");
        for name in ["subagents", "skills", "scripts", "plugins"] {
            assert!(scope.contains(name), "{name} missing from DOM scope");
        }
    }

    #[test]
    fn aggregate_prompt_sees_both_dimensions_inventory_and_cap() {
        let job = aggregate(&sample(), &opencode_like(), 1, 1).unwrap();
        assert_eq!(job.label, "AGG.1");
        let user = &job.user;
        assert!(user.contains(text::INV_SCOPE_LINE));
        assert!(user.contains(text::DOM_SCOPE_LINE));
        assert!(user.contains("# SURFACE INVENTORY"));
        assert!(user.contains("Always-on cap: 24000"));
        assert!(user.contains("KEEP_BASE"));
        assert!(user.contains("framework-invariant"));
        assert!(user.contains("domain-specific"));
        assert!(user.contains("composing THE final harness"));
    }

    #[test]
    fn propose_names_the_candidate_when_width_is_greater_than_one() {
        let job = propose(&sample(), "INV", &opencode_like(), 3, 2).unwrap();
        assert_eq!(job.label, "INV.2-of-3");
        assert!(job.user.contains("candidate 2 of 3"));
        let agg = aggregate(&sample(), &opencode_like(), 3, 2).unwrap();
        assert_eq!(agg.label, "AGG.2-of-3");
        assert!(agg.user.contains("aggregator 2 of 3"));
    }

    #[test]
    fn propose_rejects_a_bad_dimension_and_a_bad_width() {
        let err = propose(&sample(), "BOTH", &opencode_like(), 1, 1).unwrap_err();
        assert!(matches!(err, PromptError::UnknownDimension(_)));
        let err = propose(&sample(), "INV", &opencode_like(), 0, 1).unwrap_err();
        assert_eq!(err, PromptError::InvalidWidth);
        let err = propose(&sample(), "DOM", &opencode_like(), 1, 2).unwrap_err();
        assert!(matches!(err, PromptError::IndexOutOfRange { .. }));
    }

    #[test]
    fn select_mixed_and_finals_differ_and_name_the_pool() {
        let mixed = select(&sample(), 4, "mixed", "ASSET-NOTE").unwrap();
        assert_eq!(mixed.label, "select.mixed.4");
        assert!(mixed.user.contains("UNMODIFIED HARNESS"));
        assert!(mixed.user.contains("ASSET-NOTE"));
        assert!(mixed.user.contains("which of 4 candidate answers"));
        assert!(mixed.user.contains("```choice"));
        assert!(mixed.system.contains("choice"));
        let finals = select(&sample(), 2, "finals", "").unwrap();
        assert!(finals.user.contains("No candidate is privileged"));
        assert!(!finals.user.contains("UNMODIFIED HARNESS"));
    }

    #[test]
    fn select_rejects_an_unknown_pool() {
        let err = select(&sample(), 2, "ranked", "").unwrap_err();
        assert!(matches!(err, PromptError::UnknownPool(_)));
    }

    #[test]
    fn distil_prompt_asks_for_one_transferable_lesson() {
        let job = distil(&sample()).unwrap();
        assert_eq!(job.label, "distil");
        assert!(job.user.contains("<experience>"));
        assert!(job.user.contains("NO_ENTRY"));
        assert!(job.user.contains("helped"));
        assert!(job.user.contains("Ship the weekly pack"));
        assert!(job.user.contains("THE ONE LESSON THAT TRANSFERS"));
        assert!(job.system.contains("NO_ENTRY"));
    }

    #[test]
    fn reflect_prompt_includes_the_adoption_and_the_lesson_shape() {
        let job = reflect(&sample(), "AGG.1", "the pack was complete").unwrap();
        assert_eq!(job.label, "reflect");
        assert!(job.user.contains("Harness AGG.1 was adopted"));
        assert!(job.user.contains("the pack was complete"));
        assert!(job.user.contains("NO_ENTRY"));
        assert!(job.user.contains("<edits>"));
    }

    #[test]
    fn tts_pack_uses_the_tts_dimension_wording() {
        let mut bp = sample();
        bp.prompt_pack = "tts".into();
        let inv = propose(&bp, "INV", &opencode_like(), 2, 1).unwrap();
        assert!(inv
            .user
            .contains("how the agent works, independent of the subject"));
        assert!(inv.user.contains("candidate 1 of 2"));
        assert!(inv.user.contains("GENERALIZE, DO NOT MEMORIZE"));
        assert!(!inv
            .user
            .contains("You are adapting an autonomous agent's harness."));
        assert!(inv.user.contains("THREE RULES THAT DISCARD"));
        let dom = propose(&bp, "DOM", &opencode_like(), 1, 1).unwrap();
        assert!(dom.user.contains("what a professional in this field knows"));
        assert!(dom.user.contains(text::DOM_SCOPE_LINE));
        assert!(!dom.user.contains(text::INV_SCOPE_LINE));
    }

    #[test]
    fn bench_prompts_reject_measurement_words() {
        let mut bp = sample();
        bp.work = "optimize for the grader".into();
        let err = propose(&bp, "INV", &opencode_like(), 1, 1).unwrap_err();
        assert!(matches!(
            err,
            PromptError::ForbiddenWord { ref word, .. } if word == "grader"
        ));
        bp = sample();
        bp.prompt_pack = "custom".into();
        let err = distil(&bp).unwrap_err();
        assert!(matches!(err, PromptError::BadPack(_)));
    }

    #[test]
    fn inventory_census_counts_components_and_commas() {
        let surface = opencode_like();
        let mut tree = ComponentTree::new();
        tree.set_text(ComponentId::SystemPrompt, "systemprompt.md", "abcd");
        tree.set(
            ComponentId::Skills,
            vec![
                Component {
                    path: "skills/a/SKILL.md".into(),
                    content: "a".into(),
                },
                Component {
                    path: "skills/b/SKILL.md".into(),
                    content: "b".into(),
                },
            ],
        );
        tree.set_text(ComponentId::Scripts, "scripts/pack.py", "print(1)");
        let line = inventory(&surface, &tree);
        assert_eq!(line, "2 skills, 1 scripts; 4 always-on chars");

        let mut wide = ComponentTree::new();
        wide.set_text(ComponentId::Memory, "LongTermMEMORY.md", "x".repeat(1_000));
        assert_eq!(
            inventory(&surface, &wide),
            "always-on edits only; 1,000 always-on chars"
        );
    }

    #[test]
    fn codex_surface_name_renders_its_own_inventory() {
        let surface = SurfaceSpec {
            name: "codex",
            always_on: &["AGENTS.md"],
            always_on_max: 8_000,
            always_on_cap_reason: "the only always-on file".into(),
            skill_dir: ".agents/skills",
            subagent_dir: "sub_agents",
            script_dir: "scripts",
            plugin_dir: None,
            reject_empty_always_on: true,
            trigger_line: "- When {desc}, read `{name}`.\n",
        };
        let job = propose(&sample(), "DOM", &surface, 1, 1).unwrap();
        assert!(job.user.contains("`AGENTS.md`"));
        assert!(job.user.contains("Always-on cap: 8000"));
        assert!(job.user.contains("When {desc}, read `{name}`"));
        assert!(job.user.contains(".codex/hooks.json"));
        assert!(!job.user.contains("plugins (c8)"));
    }

    #[test]
    fn levers_and_the_deliverable_word_are_interpolated() {
        let job = propose(&sample(), "INV", &opencode_like(), 1, 1).unwrap();
        assert!(job.user.contains("Prefer a script for the pack manifest."));
        assert!(job.user.contains("check the\npack") || job.user.contains("check the pack"));
        let dom = propose(&sample(), "DOM", &opencode_like(), 1, 1).unwrap();
        assert!(dom.user.contains("Name the sections a pack always has."));
        assert!(dom.user.contains("operations"));
    }

    #[test]
    fn value_only_selection_drops_the_conformance_block() {
        let mut bp = sample();
        bp.selection_conformance = "value_only".into();
        bp.selection_lead = "Count every named sheet.".into();
        bp.selection_checks = "A pack has a cover and a manifest.".into();
        let job = select(&bp, 3, "finals", "").unwrap();
        assert!(job.user.contains("0. Count every named sheet."));
        assert!(job.user.contains("VALUES ARE VALUES"));
        assert!(!job.user.contains("2. CONFORMANCE"));
        assert!(job.user.contains("WHAT CORRECTNESS MEANS FOR THIS WORK"));
    }
}
