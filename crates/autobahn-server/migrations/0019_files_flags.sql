-- Research flags (AB-545, design "Research flags"). 1 if the actor files
-- research flags: a proposed task it created that carries the
-- `research-flag` label, and whose title, body, acceptance and labels no
-- other actor has changed, is a flag, which `attention` and the "Needs you"
-- badge leave out and the brief and overview count instead. Off for every
-- actor; an admin sets it with `autobahn-admin actor-flags`.
ALTER TABLE actors ADD COLUMN files_flags INTEGER NOT NULL DEFAULT 0;
