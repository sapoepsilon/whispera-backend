-- Relay-side "Mac unreachable" alerts.
-- mac_unreachable_minutes: a device's opt-in threshold (0 = off).
-- last_seen_at: last time a macos device was seen (signed request or open relay stream).
ALTER TABLE devices ADD COLUMN mac_unreachable_minutes BIGINT NOT NULL DEFAULT 0;
ALTER TABLE devices ADD COLUMN last_seen_at BIGINT;

-- One row per (Mac, phone) outage alert already sent; deleted when the Mac is seen again.
CREATE TABLE unreachable_alerts (
    mac_device    TEXT NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    phone_device  TEXT NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    sent_at       BIGINT NOT NULL,
    PRIMARY KEY (mac_device, phone_device)
);
