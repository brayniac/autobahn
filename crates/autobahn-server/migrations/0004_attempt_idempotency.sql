-- A client that retries an upload after a timeout sends the same key, so the
-- retry returns the attempt already stored instead of adding a second one.
ALTER TABLE attempts ADD COLUMN idempotency_key TEXT;
CREATE UNIQUE INDEX attempts_idempotency ON attempts (actor_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
