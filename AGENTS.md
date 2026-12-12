# AGENTS.md
Rust relay: MailWizz -> SMTP:1035 -> queue -> Stalwart verify -> Resend Broadcast (50/min, rotating API accounts).
Do NOT read the full repo. Load `.agents/skills/resend-relay/SKILL.md` first, then only the files it points to. Spec: REQUIREMENTS.md.
Rules: no secrets in logs, run fmt/clippy/test, small focused commits.
