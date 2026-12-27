-- Additive changes: a nullable column, an index, a new table, a wider column. SELECT * gains a column (info only).
-- expect-exit: 0
-- expect-class: columns_added
ALTER TABLE customers ADD COLUMN email VARCHAR(190) NULL;
ALTER TABLE orders ADD INDEX idx_status_created (status, created_at), MODIFY status VARCHAR(32) NOT NULL;
CREATE TABLE order_events (
  id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
  order_id BIGINT UNSIGNED NOT NULL,
  kind VARCHAR(20) NOT NULL,
  CONSTRAINT fk_events_order FOREIGN KEY (order_id) REFERENCES orders (id)
);
