ALTER TABLE accounts ADD COLUMN from_addresses TEXT NOT NULL DEFAULT '';

UPDATE accounts SET from_addresses = from_address WHERE from_addresses = '';

ALTER TABLE accounts ADD COLUMN from_address_index INTEGER NOT NULL DEFAULT 0;
