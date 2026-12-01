-- The prompt template an attempt's prompt, or a review's reviewer brief, was
-- rendered from. prompt_template is the template's name;
-- prompt_template_version is a sha256 (64 lowercase hex) identifying the
-- template, computed by the dispatch client from sentinel renders (see
-- docs/design.md); for reviews it is the reviewer's own value. It is the
-- same for every attempt from one template, unlike attempts.prompt_sha256,
-- which hashes the rendered prompt.
-- NULL on rows recorded before these columns existed and when the client or
-- reviewer did not send them. Kept for every customer, opted in or not.
ALTER TABLE attempts ADD COLUMN prompt_template         TEXT;
ALTER TABLE attempts ADD COLUMN prompt_template_version TEXT;
ALTER TABLE reviews  ADD COLUMN prompt_template         TEXT;
ALTER TABLE reviews  ADD COLUMN prompt_template_version TEXT;
