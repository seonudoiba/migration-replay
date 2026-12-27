-- A column the application still reads is dropped.
-- expect-exit: 1
-- expect-class: error_new
ALTER TABLE customers DROP COLUMN name;
