-- A changed trigger writes different values.
-- expect-exit: 1
-- expect-class: result_mismatch
DROP TRIGGER orders_audit;
CREATE TRIGGER orders_audit AFTER UPDATE ON orders FOR EACH ROW INSERT INTO audit (order_id, at) VALUES (NEW.id, '2000-01-01');
