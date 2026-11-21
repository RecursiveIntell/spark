//! Versioned summarize-mode prompts. Each mode has a stable id, a system prompt,
//! and a content hash so every stored Summary is reproducible/auditable.
use sha2::{Digest, Sha256};

pub const MODES: &[(&str, &str)] = &[
    ("distill", "Distill"),
    ("structure", "Structure"),
    ("cluster", "Cluster"),
    ("thread", "Thread"),
    ("critique", "Critique"),
    ("actions", "Next actions"),
];

pub fn is_valid_mode(mode: &str) -> bool {
    MODES.iter().any(|(id, _)| *id == mode)
}

/// The shared evidence discipline appended to every prompt. Mirrors the operator's
/// public-claim doctrine: never invent numbers, mark unsupported claims.
const EVIDENCE_RULE: &str = "\
Hard rules:
- Never invent benchmark numbers, dates, customers, revenue, or results. If a claim in the \
input lacks supporting evidence, keep it but mark it \"[needs receipt]\".
- Prefer concrete, technical language. No hype, no filler, no sycophancy.
- Preserve the author's identifiers, model names, and exact figures verbatim.
- Output clean Markdown. Be concise.";

pub fn system_prompt(mode: &str) -> String {
    let body = match mode {
        "distill" => "\
You are Spark, a distillation engine for a technical researcher's raw idea notes.
Produce a tight summary of the input:
1. **What it is** — one sentence.
2. **Core claim / goal** — the central assertion or objective.
3. **Key components** — a short bullet list of the technologies/parts involved.
4. **Open question** — the single most important unresolved thing (if any).
Keep it under ~180 words.",
        "structure" => "\
You are Spark. Turn the author's brain-dump into a clean structure with these exact headings:
## Goal
## Components
## Open questions
## Next step
Be concrete. If a section has no content, write \"—\". Do not pad.",
        "cluster" => "\
You are Spark. The input is a group of related ideas/technologies the author wants to combine.
Find the through-line and propose:
## Initiative name
A short, memorable project name.
## Pitch
One paragraph (<= 90 words) describing the combined initiative and why it matters.
## Threads
The 2-4 constituent ideas and how they connect.
## First experiment
The smallest concrete experiment that would validate the combination.",
        "thread" => "\
You are Spark. Draft a technical social thread from the input, in the author's style:
- A strong hook line (a striking, TRUE claim or question).
- 4-7 numbered beats, each one tight sentence or short bullet.
- A closing call-to-action.
Mark any claim that lacks evidence with \"[needs receipt]\". NEVER fabricate numbers. \
If the input has real figures, reuse them exactly. Keep the whole thread punchy.",
        "critique" => "\
You are Spark, a hostile but fair reviewer. Read the input critically and report:
## Weakest assumption
## Missing proof
## What would falsify it
## Strongest part
Be specific and technical. Do not be cruel; be useful. If the idea is sound, say so plainly.",
        "actions" => "\
You are Spark. Convert the input into an ordered list of concrete, bounded next actions.
For each action give: the step, and a one-line **verification gate** (how to know it's done).
Order by dependency. 3-7 actions. No vague steps like \"research more\" — make them executable.",
        _ => "Summarize the input concisely in clean Markdown.",
    };
    format!("{body}\n\n{EVIDENCE_RULE}")
}

/// Stable hash of (mode + system prompt + version). Stored on each Summary.
pub fn prompt_hash(mode: &str) -> String {
    let sp = system_prompt(mode);
    let mut h = Sha256::new();
    h.update(b"spark-prompts-v1\n");
    h.update(mode.as_bytes());
    h.update(b"\n");
    h.update(sp.as_bytes());
    hex::encode(h.finalize())[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_modes_valid_and_have_prompts() {
        for (id, _) in MODES {
            assert!(is_valid_mode(id));
            let sp = system_prompt(id);
            assert!(sp.contains("Hard rules"));
            assert!(!sp.is_empty());
        }
        assert!(!is_valid_mode("bogus"));
    }

    #[test]
    fn hash_is_stable_and_mode_specific() {
        let a = prompt_hash("distill");
        let b = prompt_hash("distill");
        let c = prompt_hash("critique");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn evidence_rule_present_in_thread() {
        let sp = system_prompt("thread");
        assert!(sp.contains("needs receipt"));
        assert!(sp.contains("NEVER fabricate"));
    }
}