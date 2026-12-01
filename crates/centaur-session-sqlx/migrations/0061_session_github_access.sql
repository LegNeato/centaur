-- A session can retain repository contents in its transcript and filesystem.
-- Keep the delivery guard across sandbox restarts and credential changes.
ALTER TABLE sessions ADD COLUMN github_accessed boolean NOT NULL DEFAULT false;
