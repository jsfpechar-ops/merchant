-- Brief `09r`: Shoptet identifies stock movements by `productCode`, while `product:update` and
-- `product:delete` deliveries carry the product `guid` (`products.ext_id`). Recording the merchant
-- SKU next to the GUID is what turns a `stock:movement` into an O(1) `in_stock` update instead of a
-- full catalogue rescan per delivery.
--
-- Additive only (expand -> migrate -> contract): a nullable column with no default, so existing rows
-- and every other connector keep working untouched.
ALTER TABLE products ADD COLUMN IF NOT EXISTS sku_code TEXT;

CREATE INDEX IF NOT EXISTS products_sku_code_idx ON products (tenant_id, shop_id, sku_code);
