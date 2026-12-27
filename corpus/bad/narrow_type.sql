-- A narrower type rounds stored values and truncates new ones.
-- expect-exit: 1
-- expect-class: result_mismatch
-- expect-class: warning_new
ALTER TABLE orders MODIFY total DECIMAL(12,1) NOT NULL;
