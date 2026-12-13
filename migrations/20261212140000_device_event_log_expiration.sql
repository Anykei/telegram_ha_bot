-- Concrete timestamps use the same second-level UTC value as cleanup.
-- Other non-null values are candidates for the query to check at runtime.
CREATE INDEX idx_global_log_expiration ON device_event_log (
    CASE WHEN CAST(created_at AS TEXT) GLOB '[-+0-9]*' THEN DATETIME(created_at)
         WHEN created_at IS NOT NULL THEN '' END
);
DROP INDEX IF EXISTS idx_global_log_time;
