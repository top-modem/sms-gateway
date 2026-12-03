-- The catalog has duplicate items with the same name (Ticketmaster: 1113 and 1168); a price set on
-- one of them now applies to all, and prices already set are copied to their unpriced duplicates.
UPDATE firefox_item_names
SET seller_item_price = (
    SELECT MAX(o.seller_item_price) FROM firefox_item_names o
    WHERE LOWER(TRIM(o.item_name)) = LOWER(TRIM(firefox_item_names.item_name)) AND o.item_name <> o.item_id
)
WHERE COALESCE(seller_item_price, 0) = 0
  AND TRIM(item_name) <> '' AND item_name <> item_id
  AND EXISTS (
    SELECT 1 FROM firefox_item_names o
    WHERE LOWER(TRIM(o.item_name)) = LOWER(TRIM(firefox_item_names.item_name)) AND o.seller_item_price > 0
  );
