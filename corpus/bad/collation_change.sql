-- A case-sensitive collation changes which rows a comparison matches.
-- expect-exit: 1
-- expect-class: result_mismatch
ALTER TABLE customers MODIFY name VARCHAR(100) COLLATE utf8mb4_bin NOT NULL;
