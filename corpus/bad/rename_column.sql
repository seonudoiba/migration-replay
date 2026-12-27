-- A column is renamed before the application stops using the old name.
-- expect-exit: 1
-- expect-class: error_new
ALTER TABLE customers RENAME COLUMN ref TO code;
