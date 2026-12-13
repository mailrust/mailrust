-- A contact can be removed from the address book, and it must not come back.
--
-- The book builds itself from the mail, and a removed address would come back with
-- the very next email from it: you remove a newsletter, it arrives again, and it is
-- back in the book and the suggestions. So removed entries are not erased but hidden:
-- the row stays and remembers it is not wanted here. Only the person brings it back,
-- by writing to the address or adding it to the book by hand.
ALTER TABLE contacts ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0;
