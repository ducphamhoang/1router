-- Durable "this login is dead, re-authenticate" marker. Set when a token
-- refresh is rejected permanently (invalid_grant / refresh_token_invalidated
-- ...), cleared whenever new tokens are stored (relogin). Unlike the
-- in-memory runtime state it survives a restart and covers models that have
-- not served a request yet, so the admin UI never shows a dead login as
-- healthy.
ALTER TABLE provider_oauth_state ADD COLUMN needs_reauth_at TEXT;
