-- A NOT NULL column without a default: the application's INSERTs do not set it and fail in strict mode.
-- expect-exit: 1
-- expect-class: error_new
-- expect-class: columns_added
ALTER TABLE orders ADD COLUMN channel VARCHAR(10) NOT NULL;
