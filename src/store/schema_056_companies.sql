-- Several people at one company.
--
-- A company is rarely decided by one person: emails go to the director, the buyer and
-- whoever runs the website. Until now each of them was a separate
-- conversation for the campaign: the director replied "let's discuss", and the buyer
-- got a reminder the next day as if nothing had happened.
--
-- Here the prospects of one campaign are grouped into companies, and the campaign
-- gets a rule for how to talk to such a company.

-- A prospect's company, by what they are grouped: the name from the list (the
-- "company" field), and without it the address domain if it is a company's own. At gmail.com everyone
-- is a stranger to everyone else, and such addresses have no company: an empty string.
ALTER TABLE prospects ADD COLUMN company TEXT NOT NULL DEFAULT '' COLLATE NOCASE;
CREATE INDEX idx_prospects_company ON prospects (campaign_id, company) WHERE company != '';

-- How a campaign writes to a company with several prospects:
--   ''      to each as a separate person (as it always was);
--   'stop'  writes to all, but once one replies, the others get no more
--             emails until the person decides;
--   'queue' one at a time: to the next one only if the previous one stayed silent
--             to the end of the sequence or their address does not exist.
ALTER TABLE campaigns ADD COLUMN company_rule TEXT NOT NULL DEFAULT '';

-- For existing prospects the company is the address domain, except the large mail
-- services. For new ones the client works it out itself, more precisely than this list.
UPDATE prospects
SET company = lower(CASE WHEN email != '' THEN substr(email, instr(email, '@') + 1) ELSE domain END)
WHERE lower(CASE WHEN email != '' THEN substr(email, instr(email, '@') + 1) ELSE domain END) NOT IN (
    'gmail.com', 'googlemail.com', 'outlook.com', 'hotmail.com', 'live.com', 'msn.com', 'yahoo.com', 'ymail.com',
    'yandex.ru', 'ya.ru', 'yandex.com', 'mail.ru', 'bk.ru', 'list.ru', 'inbox.ru', 'internet.ru',
    'icloud.com', 'me.com', 'mac.com', 'proton.me', 'protonmail.com', 'pm.me');
