-- Optional special device role. NULL = ordinary device; 'host' = an
-- always-on host device, allowed only for allowlisted owner accounts.
ALTER TABLE devices ADD COLUMN role TEXT;
