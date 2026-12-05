-- Sample data for local development: docker run ... postgres:17, then psql -f dev/seed.sql
CREATE SCHEMA IF NOT EXISTS analytics;
CREATE TABLE customers (
  id serial PRIMARY KEY,
  email text NOT NULL UNIQUE,
  full_name text NOT NULL,
  country text,
  created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE products (
  id serial PRIMARY KEY,
  sku text NOT NULL UNIQUE,
  name text NOT NULL,
  price_cents integer NOT NULL,
  tags text[] DEFAULT '{}',
  attributes jsonb DEFAULT '{}'
);
CREATE TABLE orders (
  id bigserial PRIMARY KEY,
  customer_id integer NOT NULL REFERENCES customers(id),
  status text NOT NULL DEFAULT 'pending',
  total_cents integer NOT NULL,
  placed_at timestamptz NOT NULL DEFAULT now(),
  notes text
);
CREATE TABLE order_items (
  order_id bigint NOT NULL REFERENCES orders(id),
  product_id integer NOT NULL REFERENCES products(id),
  quantity integer NOT NULL,
  PRIMARY KEY (order_id, product_id)
);
CREATE TABLE analytics.daily_revenue (day date PRIMARY KEY, revenue_cents bigint NOT NULL);
CREATE VIEW recent_orders AS SELECT o.*, c.email FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.placed_at > now() - interval '7 days';

INSERT INTO customers (email, full_name, country, created_at)
SELECT 'user' || g || '@example.com', 'Customer ' || g,
       (ARRAY['US','DE','BR','FR','JP','CA'])[1 + g % 6], now() - (g || ' hours')::interval
FROM generate_series(1, 5000) g;
INSERT INTO products (sku, name, price_cents, tags, attributes)
SELECT 'SKU-' || lpad(g::text, 5, '0'), 'Product ' || g, 199 + (g * 37) % 20000,
       ARRAY['tag' || g % 5, 'tag' || g % 7], jsonb_build_object('color', (ARRAY['red','blue','green'])[1 + g % 3], 'weight', g % 50)
         || jsonb_build_object('dims', jsonb_build_object('w', 10 + g % 30, 'h', 5 + g % 20, 'unit', 'cm'))
         || CASE WHEN g % 4 = 0 THEN jsonb_build_object('variants', jsonb_build_array(
              jsonb_build_object('size', 'S', 'stock', g % 9), jsonb_build_object('size', 'L', 'stock', g % 5)))
            ELSE '{}'::jsonb END
FROM generate_series(1, 800) g;
INSERT INTO orders (customer_id, status, total_cents, placed_at, notes)
SELECT 1 + g % 5000, (ARRAY['pending','paid','shipped','cancelled'])[1 + g % 4], 500 + (g * 91) % 50000,
       now() - (g || ' minutes')::interval, CASE WHEN g % 10 = 0 THEN NULL ELSE 'note ' || g END
FROM generate_series(1, 200000) g;
INSERT INTO order_items SELECT g, 1 + g % 800, 1 + g % 4 FROM generate_series(1, 200000) g;
INSERT INTO analytics.daily_revenue SELECT d::date, (random() * 1e7)::bigint FROM generate_series(now() - interval '365 days', now(), interval '1 day') d;
ANALYZE;

-- Showcase: an enum (autocompletes its values), comments (shown in
-- completion), and a function that raises a NOTICE (shown under the results).
CREATE TYPE fulfillment AS ENUM ('awaiting_stock', 'packed', 'out_for_delivery', 'delivered', 'returned');
ALTER TABLE orders ADD COLUMN fulfillment fulfillment;
UPDATE orders SET fulfillment = (enum_range(NULL::fulfillment))[1 + id % 5] WHERE status IN ('paid', 'shipped');
COMMENT ON TABLE orders IS 'One row per checkout';
COMMENT ON COLUMN orders.customer_id IS 'Customer who placed the order';
COMMENT ON COLUMN orders.total_cents IS 'Order total including tax, in cents';
COMMENT ON COLUMN orders.fulfillment IS 'Warehouse progress; NULL until paid';
COMMENT ON COLUMN customers.country IS 'ISO 3166-1 alpha-2 code';
CREATE FUNCTION refresh_order_stats() RETURNS integer LANGUAGE plpgsql AS $$
DECLARE n integer;
BEGIN
  SELECT count(*) INTO n FROM orders WHERE placed_at > now() - interval '1 day';
  RAISE NOTICE 'orders in the last day: %', n;
  IF n = 0 THEN RAISE WARNING 'no orders today'; END IF;
  RETURN n;
END $$;
ANALYZE orders;
