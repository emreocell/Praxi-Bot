-- Resolve pending paid calls without scanning every audit row for the user.
CREATE INDEX idx_audit_log_user_run_action ON audit_log(user_id, run_id, action);
