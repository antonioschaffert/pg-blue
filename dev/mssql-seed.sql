-- The shop sample data for SQL Server / Azure SQL Edge (T-SQL).
-- Loaded by dev/envs.sh into the `shop` database on localhost:1433.

CREATE TABLE dbo.customers (
  id INT IDENTITY(1,1) PRIMARY KEY,
  email NVARCHAR(255) NOT NULL UNIQUE,
  full_name NVARCHAR(255) NOT NULL,
  country CHAR(2),
  created_at DATETIME2 NOT NULL DEFAULT SYSDATETIME()
);

CREATE TABLE dbo.products (
  id INT IDENTITY(1,1) PRIMARY KEY,
  sku VARCHAR(32) NOT NULL UNIQUE,
  name NVARCHAR(255) NOT NULL,
  price_cents INT NOT NULL,
  attributes NVARCHAR(MAX) CHECK (attributes IS NULL OR ISJSON(attributes) = 1)
);

CREATE TABLE dbo.orders (
  id BIGINT IDENTITY(1,1) PRIMARY KEY,
  customer_id INT NOT NULL REFERENCES dbo.customers(id),
  status VARCHAR(16) NOT NULL DEFAULT 'pending',
  total DECIMAL(12,2) NOT NULL,
  placed_at DATETIME2 NOT NULL DEFAULT SYSDATETIME(),
  notes NVARCHAR(MAX)
);

CREATE TABLE dbo.order_items (
  order_id BIGINT NOT NULL REFERENCES dbo.orders(id),
  product_id INT NOT NULL REFERENCES dbo.products(id),
  quantity INT NOT NULL,
  CONSTRAINT pk_order_items PRIMARY KEY (order_id, product_id)
);

-- A numbers table to generate rows.
SELECT TOP (20000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n
INTO #seq
FROM sys.all_objects a CROSS JOIN sys.all_objects b;

INSERT INTO dbo.customers (email, full_name, country, created_at)
SELECT CONCAT('user', n, '@example.com'), CONCAT('Customer ', n),
       CHOOSE(1 + n % 6, 'US', 'DE', 'BR', 'FR', 'JP', 'CA'),
       DATEADD(HOUR, -n, SYSDATETIME())
FROM #seq WHERE n <= 5000;

INSERT INTO dbo.products (sku, name, price_cents, attributes)
SELECT CONCAT('SKU-', RIGHT(CONCAT('00000', n), 5)), CONCAT('Product ', n), 199 + (n * 37) % 20000,
       CONCAT('{"color":"', CHOOSE(1 + n % 3, 'red', 'blue', 'green'), '","weight":', n % 50,
              ',"dims":{"w":', 10 + n % 30, ',"h":', 5 + n % 20, ',"unit":"cm"}}')
FROM #seq WHERE n <= 800;

INSERT INTO dbo.orders (customer_id, status, total, placed_at)
SELECT 1 + n % 5000, CHOOSE(1 + n % 4, 'pending', 'paid', 'shipped', 'cancelled'),
       (500 + (n * 91) % 50000) / 100.0, DATEADD(MINUTE, -n, SYSDATETIME())
FROM #seq;

INSERT INTO dbo.order_items (order_id, product_id, quantity)
SELECT n, 1 + n % 800, 1 + n % 4 FROM #seq;

DROP TABLE #seq;
GO

CREATE VIEW dbo.recent_orders AS
SELECT * FROM dbo.orders WHERE placed_at > DATEADD(DAY, -7, SYSDATETIME());
GO
