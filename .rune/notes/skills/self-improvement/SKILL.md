---
name: self-improvement
description: Guides Rune in auditing its own codebase, checking test coverage, optimizing prompt guidelines, validating .rune notes, and performing autonomous self-refinement cycles. Use whenever tasked with self-analysis, meta-programming, codebase audits, or refining Rune's own capabilities.
tags: ["skill", "meta", "self-improvement", "architecture", "audit"]
---

# Self-Improvement & Meta-Analysis Skill

This skill enables Rune to perform structured self-audits and continuous self-improvement across its codebase (`src/`), knowledge notes (`.rune/notes/`), and skill ecosystem.

## Core Capabilities
1. **Codebase Health Audit**: Check Rust compilation status (`cargo check`), run unit & integration tests (`cargo test`), and inspect lint warnings.
2. **Knowledge Note Verification**: Ensure all conceptual notes and skill markdown files adhere to valid frontmatter schemas and have accurate cross-references.
3. **Automated Skill Packaging**: Package new capabilities into modular skill folders with accompanying helper scripts under `scripts/`.
4. **Memory Integration**: Record successful refactor patterns and compiler fixes in Rune's persistent memory store.

## Quick Actions
- Run cargo test suite: `cargo test`
- Audit skill structures: Check `.rune/notes/skills/` for valid `SKILL.md` or `.md` frontmatter.
