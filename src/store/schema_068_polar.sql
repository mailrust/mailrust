-- Licenses issued by payment through Polar (mailrust.com only).
--
-- One paid order gives one license: the first for a new subscription, the next one
-- for each renewal, starting the day after the previous ends. The order number
-- makes a repeated webhook harmless; the subscription number links the licenses
-- of one subscription, so the customer's installation can fetch the next key by
-- itself; the customer number opens Polar's own portal (cards, invoices, cancelling).
ALTER TABLE issued_licenses ADD COLUMN polar_order TEXT NOT NULL DEFAULT '';
ALTER TABLE issued_licenses ADD COLUMN polar_subscription TEXT NOT NULL DEFAULT '';
ALTER TABLE issued_licenses ADD COLUMN polar_customer TEXT NOT NULL DEFAULT '';
CREATE UNIQUE INDEX idx_issued_licenses_polar_order ON issued_licenses (polar_order) WHERE polar_order != '';
CREATE INDEX idx_issued_licenses_polar_subscription ON issued_licenses (polar_subscription) WHERE polar_subscription != '';
