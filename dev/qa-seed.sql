-- QA drift on top of dev/seed.sql: the QA instance is "one release ahead" of
-- dev, so the two windows show visibly different schemas, data and JSON keys.
-- Applied by dev/envs.sh after seed.sql.

-- A column dev doesn't have yet.
ALTER TABLE customers ADD COLUMN loyalty_tier text;
UPDATE customers SET loyalty_tier = (ARRAY['bronze','silver','gold','platinum'])[1 + id % 4];

-- A new table with a foreign key (shows up in joins and "Suggest queries").
CREATE TABLE refunds (
  id bigserial PRIMARY KEY,
  order_id bigint NOT NULL REFERENCES orders(id),
  amount_cents integer NOT NULL,
  reason text NOT NULL,
  status text NOT NULL DEFAULT 'requested',
  created_at timestamptz NOT NULL DEFAULT now()
);
INSERT INTO refunds (order_id, amount_cents, reason, status, created_at)
SELECT g * 37, 100 + (g * 53) % 5000,
       (ARRAY['damaged','late','wrong item','changed mind'])[1 + g % 4],
       (ARRAY['requested','approved','paid','rejected'])[1 + g % 4],
       now() - (g || ' hours')::interval
FROM generate_series(1, 2500) g;

-- New JSON keys in products.attributes: a `warranty` object and a `badges` array.
UPDATE products
SET attributes = attributes
  || jsonb_build_object('warranty', jsonb_build_object('months', 12 + 12 * (id % 3), 'provider', (ARRAY['acme','globex'])[1 + id % 2]))
  || CASE WHEN id % 3 = 0 THEN jsonb_build_object('badges', jsonb_build_array('new', 'eco')) ELSE '{}'::jsonb END;

-- Different data: QA has run a price change.
UPDATE products SET price_cents = (price_cents * 1.1)::int;

ANALYZE;
