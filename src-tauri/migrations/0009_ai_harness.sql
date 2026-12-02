-- 0009 AI Harness: connect local AI harnesses (Antigravity, WorkBuddy, Codex, Claude Code, etc.) without API keys.

ALTER TABLE model_profiles ADD COLUMN provider_kind TEXT NOT NULL DEFAULT 'openai_compat';
ALTER TABLE model_profiles ADD COLUMN harness TEXT NOT NULL DEFAULT '';
