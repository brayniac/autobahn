-- A token with an expiry is refused once the service clock reaches it.
-- NULL means the token does not expire.
ALTER TABLE tokens ADD COLUMN expires_at INTEGER;
