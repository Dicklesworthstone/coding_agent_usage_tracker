-- Preserve the complete typed provider observation alongside indexed history fields.
-- NULL marks legacy or normalized-only rows; no missing fields are invented.
-- Documents carry their own version so unsupported future data fails explicitly.
ALTER TABLE usage_snapshots ADD COLUMN usage_json TEXT;
