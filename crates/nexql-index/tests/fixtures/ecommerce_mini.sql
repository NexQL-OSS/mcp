-- ecommerce_mini: a 24-relation shop schema for search_schema ranking tests.
--
-- A small stand-in for the 1 GB `ecommerce_core` database that the
-- public-readiness "Batch 3" before/after queries were run against. The names,
-- schemas and comments are chosen so that those queries have the same traps:
-- billing.transactions sits next to orders.orders, status history tables
-- mention "order" in every column, and two materialized views summarise sales.
--
-- Applied to an empty database. Keep it stable: tests/search_ranking.rs encodes
-- expected rankings against this exact text. Separate from seed_schema.sql,
-- which the golden-file parity test depends on.

CREATE SCHEMA customers;
CREATE SCHEMA products;
CREATE SCHEMA orders;
CREATE SCHEMA billing;
CREATE SCHEMA inventory;
CREATE SCHEMA auth;
CREATE SCHEMA analytics;

-- customers ---------------------------------------------------------------

CREATE TABLE customers.users (
  id         bigserial PRIMARY KEY,
  email      text NOT NULL UNIQUE,
  full_name  text NOT NULL,
  phone      text,
  created_at timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE customers.users IS 'Registered shoppers. One row per customer account.';
COMMENT ON COLUMN customers.users.email IS 'Login and contact address';
COMMENT ON COLUMN customers.users.full_name IS 'Name as entered at signup';

CREATE TABLE customers.addresses (
  id          bigserial PRIMARY KEY,
  user_id     bigint NOT NULL REFERENCES customers.users (id),
  kind        text NOT NULL DEFAULT 'shipping',
  line1       text NOT NULL,
  line2       text,
  city        text NOT NULL,
  region      text,
  postal_code text NOT NULL,
  country     char(2) NOT NULL,
  is_default  boolean NOT NULL DEFAULT false
);
COMMENT ON TABLE customers.addresses IS 'Shipping and billing addresses saved by customers';
COMMENT ON COLUMN customers.addresses.kind IS 'shipping or billing';
COMMENT ON COLUMN customers.addresses.postal_code IS 'ZIP or postcode';

CREATE TABLE customers.payment_methods (
  id          bigserial PRIMARY KEY,
  user_id     bigint NOT NULL REFERENCES customers.users (id),
  provider    text NOT NULL,
  last4       char(4),
  expires_on  date,
  is_default  boolean NOT NULL DEFAULT false
);
COMMENT ON TABLE customers.payment_methods IS 'Cards and wallets a customer saved for checkout';
COMMENT ON COLUMN customers.payment_methods.provider IS 'Card network or wallet name';

CREATE TABLE customers.wishlists (
  user_id    bigint NOT NULL REFERENCES customers.users (id),
  product_id bigint NOT NULL,
  added_at   timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (user_id, product_id)
);
COMMENT ON TABLE customers.wishlists IS 'Products a customer saved for later';

-- products ----------------------------------------------------------------

CREATE TABLE products.categories (
  id        serial PRIMARY KEY,
  parent_id integer REFERENCES products.categories (id),
  name      text NOT NULL,
  slug      text NOT NULL UNIQUE
);
COMMENT ON TABLE products.categories IS 'Product category tree';

CREATE TABLE products.products (
  id          bigserial PRIMARY KEY,
  category_id integer NOT NULL REFERENCES products.categories (id),
  sku         text NOT NULL UNIQUE,
  title       text NOT NULL,
  description text,
  unit_price  numeric(12, 2) NOT NULL,
  is_active   boolean NOT NULL DEFAULT true
);
COMMENT ON TABLE products.products IS 'Catalog of items for sale';
COMMENT ON COLUMN products.products.sku IS 'Stock keeping unit, unique per product';
COMMENT ON COLUMN products.products.unit_price IS 'List price in the store currency';

CREATE TABLE products.product_images (
  id         bigserial PRIMARY KEY,
  product_id bigint NOT NULL REFERENCES products.products (id),
  url        text NOT NULL,
  position   integer NOT NULL DEFAULT 0
);
COMMENT ON TABLE products.product_images IS 'Photos shown on a product page';

CREATE TABLE products.reviews (
  id         bigserial PRIMARY KEY,
  product_id bigint NOT NULL REFERENCES products.products (id),
  user_id    bigint NOT NULL REFERENCES customers.users (id),
  rating     smallint NOT NULL CHECK (rating BETWEEN 1 AND 5),
  body       text,
  created_at timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE products.reviews IS 'Star ratings and comments left by customers';

-- orders ------------------------------------------------------------------

CREATE TABLE orders.orders (
  id           bigserial PRIMARY KEY,
  user_id      bigint NOT NULL REFERENCES customers.users (id),
  status       text NOT NULL DEFAULT 'pending',
  total_amount numeric(12, 2) NOT NULL,
  currency     char(3) NOT NULL DEFAULT 'USD',
  placed_at    timestamptz NOT NULL DEFAULT now(),
  cancelled_at timestamptz
);
COMMENT ON TABLE orders.orders IS 'Customer orders. One row per checkout.';
COMMENT ON COLUMN orders.orders.status IS 'pending, confirmed, shipped, delivered or cancelled';
COMMENT ON COLUMN orders.orders.total_amount IS 'Order total including tax and shipping';
COMMENT ON COLUMN orders.orders.cancelled_at IS 'Set when the order is cancelled';

CREATE TABLE orders.order_items (
  id         bigserial PRIMARY KEY,
  order_id   bigint NOT NULL REFERENCES orders.orders (id),
  product_id bigint NOT NULL REFERENCES products.products (id),
  quantity   integer NOT NULL CHECK (quantity > 0),
  unit_price numeric(12, 2) NOT NULL
);
COMMENT ON TABLE orders.order_items IS 'Line items on an order';
COMMENT ON COLUMN orders.order_items.unit_price IS 'Price per unit at the time of purchase';

CREATE TABLE orders.order_status_history (
  id          bigserial PRIMARY KEY,
  order_id    bigint NOT NULL REFERENCES orders.orders (id),
  from_status text,
  to_status   text NOT NULL,
  changed_by  text,
  changed_at  timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE orders.order_status_history IS 'Audit trail of order status changes';
COMMENT ON COLUMN orders.order_status_history.to_status IS 'Status the order moved to';

CREATE TABLE orders.shipments (
  id         bigserial PRIMARY KEY,
  order_id   bigint NOT NULL REFERENCES orders.orders (id),
  address_id bigint NOT NULL REFERENCES customers.addresses (id),
  carrier    text,
  tracking   text,
  shipped_at timestamptz,
  delivered_at timestamptz
);
COMMENT ON TABLE orders.shipments IS 'Parcels sent to the customer for an order';

-- billing -----------------------------------------------------------------

CREATE TABLE billing.transactions (
  id                bigserial PRIMARY KEY,
  order_id          bigint NOT NULL REFERENCES orders.orders (id),
  payment_method_id bigint REFERENCES customers.payment_methods (id),
  kind              text NOT NULL,
  amount            numeric(12, 2) NOT NULL,
  gateway_ref       text,
  created_at        timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE billing.transactions IS 'Payment gateway events: charges, captures and refunds';
COMMENT ON COLUMN billing.transactions.kind IS 'charge, capture or refund';
COMMENT ON COLUMN billing.transactions.gateway_ref IS 'Reference returned by the payment gateway';

CREATE TABLE billing.invoices (
  id         bigserial PRIMARY KEY,
  order_id   bigint NOT NULL REFERENCES orders.orders (id),
  number     text NOT NULL UNIQUE,
  issued_on  date NOT NULL,
  due_on     date,
  paid_on    date
);
COMMENT ON TABLE billing.invoices IS 'Invoices issued to customers';

CREATE TABLE billing.refunds (
  id             bigserial PRIMARY KEY,
  transaction_id bigint NOT NULL REFERENCES billing.transactions (id),
  amount         numeric(12, 2) NOT NULL,
  reason         text,
  refunded_at    timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE billing.refunds IS 'Money returned to customers';

-- inventory ---------------------------------------------------------------

CREATE TABLE inventory.warehouses (
  id      serial PRIMARY KEY,
  code    text NOT NULL UNIQUE,
  name    text NOT NULL,
  city    text,
  country char(2)
);
COMMENT ON TABLE inventory.warehouses IS 'Fulfilment centres that hold stock';

CREATE TABLE inventory.stock_levels (
  warehouse_id integer NOT NULL REFERENCES inventory.warehouses (id),
  product_id   bigint NOT NULL REFERENCES products.products (id),
  on_hand      integer NOT NULL DEFAULT 0,
  reorder_at   integer NOT NULL DEFAULT 0,
  PRIMARY KEY (warehouse_id, product_id)
);
COMMENT ON TABLE inventory.stock_levels IS 'Units on hand per product and warehouse (inventory levels)';
COMMENT ON COLUMN inventory.stock_levels.on_hand IS 'Units currently in stock';
COMMENT ON COLUMN inventory.stock_levels.reorder_at IS 'Reorder when on_hand falls to this level';

CREATE TABLE inventory.stock_movements (
  id           bigserial PRIMARY KEY,
  warehouse_id integer NOT NULL REFERENCES inventory.warehouses (id),
  product_id   bigint NOT NULL REFERENCES products.products (id),
  delta        integer NOT NULL,
  reason       text NOT NULL,
  moved_at     timestamptz NOT NULL DEFAULT now()
);
COMMENT ON TABLE inventory.stock_movements IS 'Every stock increase or decrease, with a reason';

-- auth --------------------------------------------------------------------

CREATE TABLE auth.accounts (
  id            bigserial PRIMARY KEY,
  user_id       bigint NOT NULL REFERENCES customers.users (id),
  password_hash text NOT NULL,
  last_login_at timestamptz
);
COMMENT ON TABLE auth.accounts IS 'Login credentials for customer accounts';

CREATE TABLE auth.sessions (
  id         uuid PRIMARY KEY,
  account_id bigint NOT NULL REFERENCES auth.accounts (id),
  token_hash text NOT NULL,
  expires_at timestamptz NOT NULL
);
COMMENT ON TABLE auth.sessions IS 'Signed-in browser sessions';

CREATE TABLE auth.api_keys (
  id         bigserial PRIMARY KEY,
  account_id bigint NOT NULL REFERENCES auth.accounts (id),
  key_hash   text NOT NULL,
  scopes     text[] NOT NULL DEFAULT '{}',
  revoked_at timestamptz
);
COMMENT ON TABLE auth.api_keys IS 'Keys issued to integrations and partner apps';

CREATE TABLE auth.roles (
  id   serial PRIMARY KEY,
  name text NOT NULL UNIQUE
);
COMMENT ON TABLE auth.roles IS 'Staff roles such as support and admin';

-- analytics ---------------------------------------------------------------

CREATE TABLE analytics.web_traffic (
  id         bigserial PRIMARY KEY,
  visited_on date NOT NULL,
  page       text NOT NULL,
  visits     integer NOT NULL,
  referrer   text
);
COMMENT ON TABLE analytics.web_traffic IS 'Daily storefront page visits';

CREATE MATERIALIZED VIEW analytics.mv_daily_sales_summary AS
SELECT date_trunc('day', o.placed_at)::date AS sales_date,
       count(*)                            AS orders_count,
       sum(o.total_amount)                 AS revenue
FROM orders.orders o
WHERE o.status <> 'cancelled'
GROUP BY 1;
COMMENT ON MATERIALIZED VIEW analytics.mv_daily_sales_summary IS 'Revenue and order counts per day';
COMMENT ON COLUMN analytics.mv_daily_sales_summary.revenue IS 'Sum of order totals, cancelled orders excluded';

CREATE MATERIALIZED VIEW analytics.mv_category_performance AS
SELECT c.name                                AS category,
       sum(i.quantity)                       AS units_sold,
       sum(i.quantity * i.unit_price)        AS revenue
FROM orders.order_items i
JOIN products.products p ON p.id = i.product_id
JOIN products.categories c ON c.id = p.category_id
GROUP BY c.name;
COMMENT ON MATERIALIZED VIEW analytics.mv_category_performance IS 'Units sold and revenue per product category';

-- functions ---------------------------------------------------------------

CREATE FUNCTION orders.sp_cancel_order(p_order_id bigint) RETURNS void
LANGUAGE sql AS $$
  UPDATE orders.orders SET status = 'cancelled', cancelled_at = now() WHERE id = p_order_id;
$$;
COMMENT ON FUNCTION orders.sp_cancel_order(bigint) IS 'Cancel an order and stamp the time';

CREATE FUNCTION analytics.refresh_sales_summaries() RETURNS void
LANGUAGE sql AS $$
  REFRESH MATERIALIZED VIEW analytics.mv_daily_sales_summary;
$$;
COMMENT ON FUNCTION analytics.refresh_sales_summaries() IS 'Rebuild the daily sales summary';
