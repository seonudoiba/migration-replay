-- Dropping the foreign key and its index keeps every answer the same, but lookups by customer_id become full scans
-- of orders (200,000 rows). The plan comparison must catch it.
-- expect-exit: 1
-- expect-class: plan_regression
ALTER TABLE orders DROP FOREIGN KEY fk_orders_customer;
ALTER TABLE orders DROP INDEX fk_orders_customer;
