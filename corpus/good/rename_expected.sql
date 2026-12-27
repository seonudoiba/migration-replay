-- The rename from bad/rename_column.sql, declared in rename_expected.toml: reported as expected, not blocking.
-- expect-exit: 0
-- expect-expected: error_new
ALTER TABLE customers RENAME COLUMN ref TO code;
