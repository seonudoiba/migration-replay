-- Widening a DECIMAL keeps every answer the same, but MySQL can only do it by copying the table, which blocks
-- writes to orders (200,000 rows) while it runs. The algorithm probe must flag it with its duration.
-- expect-exit: 1
-- expect-class: ddl_blocks_writes
ALTER TABLE orders MODIFY total DECIMAL(14,2) NOT NULL;
-- locks: on
-- expect-lock-class: lock_wait
