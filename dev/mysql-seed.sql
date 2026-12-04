-- The shop sample data for MySQL 8+ (same shape as dev/seed.sql, MySQL syntax).
-- Loaded by dev/envs.sh into the `shop` database on localhost:3306.

CREATE TABLE customers (
  id INT AUTO_INCREMENT PRIMARY KEY,
  email VARCHAR(255) NOT NULL UNIQUE,
  full_name VARCHAR(255) NOT NULL,
  country VARCHAR(2),
  created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE products (
  id INT AUTO_INCREMENT PRIMARY KEY,
  sku VARCHAR(32) NOT NULL UNIQUE,
  name VARCHAR(255) NOT NULL,
  price_cents INT NOT NULL,
  attributes JSON
);

CREATE TABLE orders (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  customer_id INT NOT NULL,
  status VARCHAR(16) NOT NULL DEFAULT 'pending',
  total_cents INT NOT NULL,
  placed_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
  notes TEXT,
  CONSTRAINT fk_orders_customer FOREIGN KEY (customer_id) REFERENCES customers(id)
);

CREATE TABLE order_items (
  order_id BIGINT NOT NULL,
  product_id INT NOT NULL,
  quantity INT NOT NULL,
  PRIMARY KEY (order_id, product_id),
  CONSTRAINT fk_items_order FOREIGN KEY (order_id) REFERENCES orders(id),
  CONSTRAINT fk_items_product FOREIGN KEY (product_id) REFERENCES products(id)
);

-- A numbers table to generate rows (MySQL has no generate_series).
SET SESSION cte_max_recursion_depth = 20000;
CREATE TEMPORARY TABLE seq (n INT PRIMARY KEY);
INSERT INTO seq (n)
WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 20000)
SELECT n FROM s;

INSERT INTO customers (email, full_name, country, created_at)
SELECT CONCAT('user', n, '@example.com'), CONCAT('Customer ', n),
       ELT(1 + n % 6, 'US', 'DE', 'BR', 'FR', 'JP', 'CA'),
       NOW() - INTERVAL n HOUR
FROM seq WHERE n <= 5000;

INSERT INTO products (sku, name, price_cents, attributes)
SELECT CONCAT('SKU-', LPAD(n, 5, '0')), CONCAT('Product ', n), 199 + (n * 37) % 20000,
       JSON_OBJECT('color', ELT(1 + n % 3, 'red', 'blue', 'green'), 'weight', n % 50,
                   'dims', JSON_OBJECT('w', 10 + n % 30, 'h', 5 + n % 20, 'unit', 'cm'))
FROM seq WHERE n <= 800;

INSERT INTO orders (customer_id, status, total_cents, placed_at)
SELECT 1 + n % 5000, ELT(1 + n % 4, 'pending', 'paid', 'shipped', 'cancelled'),
       500 + (n * 91) % 50000, NOW() - INTERVAL n MINUTE
FROM seq;

INSERT INTO order_items (order_id, product_id, quantity)
SELECT n, 1 + n % 800, 1 + n % 4 FROM seq;

CREATE VIEW recent_orders AS
SELECT * FROM orders WHERE placed_at > NOW() - INTERVAL 7 DAY;

DROP TEMPORARY TABLE seq;
ANALYZE TABLE customers, products, orders, order_items;
