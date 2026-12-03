-- Rejected uploads were recorded with the error text (e.g. key不存在) as their batch id.
DELETE FROM firefox_batch_uploads WHERE batch_id NOT LIKE 'BATCH%';
