// SPDX-License-Identifier: AGPL-3.0-only
//! A recipient's time zone, from what is known about them.
//!
//! An email that arrives at nine in the morning gets read; one that arrives at three at night is
//! found in the morning under twenty others. A campaign knows its sending hours, but
//! "from ten to five" in Moscow and in San Francisco are different seven hours.
//!
//! The zone is taken from the most reliable thing there is: one named in the list, then
//! the city, the country, the phone code and finally the country domain in the address.
//! A `.com` domain says nothing, and we will not guess by it: then
//! the email goes by the campaign's hours, as it always did.

use chrono_tz::Tz;

/// Where the zone came from, for the label in the recipient card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Named in the list: a "timezone" field, or its Russian name.
    Named,
    City,
    Country,
    Phone,
    /// The country domain in the address or the site.
    Domain,
}

impl Source {
    pub fn key(self) -> &'static str {
        match self {
            Source::Named => "named",
            Source::City => "city",
            Source::Country => "country",
            Source::Phone => "phone",
            Source::Domain => "domain",
        }
    }
}

/// A country: code, domain, phone code, names (as written in lists) and
/// zone. For a country with several zones, the one where most people live,
/// or the middle: an error of an hour or two is better than an email by someone else's day.
struct Country {
    code: &'static str,
    phone: &'static str,
    names: &'static [&'static str],
    zone: &'static str,
}

const COUNTRIES: &[Country] = &[
    Country { code: "ru", phone: "7", names: &["россия", "рф", "russia", "russian federation"], zone: "Europe/Moscow" },
    Country { code: "by", phone: "375", names: &["беларусь", "белоруссия", "belarus"], zone: "Europe/Minsk" },
    Country { code: "ua", phone: "380", names: &["украина", "ukraine"], zone: "Europe/Kyiv" },
    Country { code: "kz", phone: "77", names: &["казахстан", "kazakhstan"], zone: "Asia/Almaty" },
    Country { code: "uz", phone: "998", names: &["узбекистан", "uzbekistan"], zone: "Asia/Tashkent" },
    Country { code: "kg", phone: "996", names: &["киргизия", "кыргызстан", "kyrgyzstan"], zone: "Asia/Bishkek" },
    Country { code: "am", phone: "374", names: &["армения", "armenia"], zone: "Asia/Yerevan" },
    Country { code: "ge", phone: "995", names: &["грузия", "georgia"], zone: "Asia/Tbilisi" },
    Country { code: "az", phone: "994", names: &["азербайджан", "azerbaijan"], zone: "Asia/Baku" },
    Country { code: "md", phone: "373", names: &["молдова", "молдавия", "moldova"], zone: "Europe/Chisinau" },
    Country { code: "ee", phone: "372", names: &["эстония", "estonia"], zone: "Europe/Tallinn" },
    Country { code: "lv", phone: "371", names: &["латвия", "latvia"], zone: "Europe/Riga" },
    Country { code: "lt", phone: "370", names: &["литва", "lithuania"], zone: "Europe/Vilnius" },
    Country { code: "pl", phone: "48", names: &["польша", "poland", "polska"], zone: "Europe/Warsaw" },
    Country { code: "de", phone: "49", names: &["германия", "germany", "deutschland"], zone: "Europe/Berlin" },
    Country { code: "at", phone: "43", names: &["австрия", "austria"], zone: "Europe/Vienna" },
    Country { code: "ch", phone: "41", names: &["швейцария", "switzerland"], zone: "Europe/Zurich" },
    Country { code: "fr", phone: "33", names: &["франция", "france"], zone: "Europe/Paris" },
    Country { code: "be", phone: "32", names: &["бельгия", "belgium"], zone: "Europe/Brussels" },
    Country { code: "nl", phone: "31", names: &["нидерланды", "голландия", "netherlands", "holland"], zone: "Europe/Amsterdam" },
    Country { code: "uk", phone: "44", names: &["великобритания", "англия", "united kingdom", "uk", "great britain", "england"], zone: "Europe/London" },
    Country { code: "gb", phone: "44", names: &[], zone: "Europe/London" },
    Country { code: "ie", phone: "353", names: &["ирландия", "ireland"], zone: "Europe/Dublin" },
    Country { code: "es", phone: "34", names: &["испания", "spain", "españa"], zone: "Europe/Madrid" },
    Country { code: "pt", phone: "351", names: &["португалия", "portugal"], zone: "Europe/Lisbon" },
    Country { code: "it", phone: "39", names: &["италия", "italy", "italia"], zone: "Europe/Rome" },
    Country { code: "gr", phone: "30", names: &["греция", "greece"], zone: "Europe/Athens" },
    Country { code: "cz", phone: "420", names: &["чехия", "czechia", "czech republic"], zone: "Europe/Prague" },
    Country { code: "sk", phone: "421", names: &["словакия", "slovakia"], zone: "Europe/Bratislava" },
    Country { code: "hu", phone: "36", names: &["венгрия", "hungary"], zone: "Europe/Budapest" },
    Country { code: "ro", phone: "40", names: &["румыния", "romania"], zone: "Europe/Bucharest" },
    Country { code: "bg", phone: "359", names: &["болгария", "bulgaria"], zone: "Europe/Sofia" },
    Country { code: "rs", phone: "381", names: &["сербия", "serbia"], zone: "Europe/Belgrade" },
    Country { code: "hr", phone: "385", names: &["хорватия", "croatia"], zone: "Europe/Zagreb" },
    Country { code: "si", phone: "386", names: &["словения", "slovenia"], zone: "Europe/Ljubljana" },
    Country { code: "se", phone: "46", names: &["швеция", "sweden"], zone: "Europe/Stockholm" },
    Country { code: "no", phone: "47", names: &["норвегия", "norway"], zone: "Europe/Oslo" },
    Country { code: "dk", phone: "45", names: &["дания", "denmark"], zone: "Europe/Copenhagen" },
    Country { code: "fi", phone: "358", names: &["финляндия", "finland"], zone: "Europe/Helsinki" },
    Country { code: "tr", phone: "90", names: &["турция", "turkey", "türkiye"], zone: "Europe/Istanbul" },
    Country { code: "il", phone: "972", names: &["израиль", "israel"], zone: "Asia/Jerusalem" },
    Country { code: "ae", phone: "971", names: &["оаэ", "эмираты", "uae", "united arab emirates"], zone: "Asia/Dubai" },
    Country { code: "sa", phone: "966", names: &["саудовская аравия", "saudi arabia"], zone: "Asia/Riyadh" },
    Country { code: "in", phone: "91", names: &["индия", "india"], zone: "Asia/Kolkata" },
    Country { code: "cn", phone: "86", names: &["китай", "china"], zone: "Asia/Shanghai" },
    Country { code: "hk", phone: "852", names: &["гонконг", "hong kong"], zone: "Asia/Hong_Kong" },
    Country { code: "jp", phone: "81", names: &["япония", "japan"], zone: "Asia/Tokyo" },
    Country { code: "kr", phone: "82", names: &["корея", "южная корея", "south korea", "korea"], zone: "Asia/Seoul" },
    Country { code: "sg", phone: "65", names: &["сингапур", "singapore"], zone: "Asia/Singapore" },
    Country { code: "th", phone: "66", names: &["таиланд", "thailand"], zone: "Asia/Bangkok" },
    Country { code: "vn", phone: "84", names: &["вьетнам", "vietnam"], zone: "Asia/Ho_Chi_Minh" },
    Country { code: "id", phone: "62", names: &["индонезия", "indonesia"], zone: "Asia/Jakarta" },
    Country { code: "au", phone: "61", names: &["австралия", "australia"], zone: "Australia/Sydney" },
    Country { code: "nz", phone: "64", names: &["новая зеландия", "new zealand"], zone: "Pacific/Auckland" },
    // America: the States and Canada share one code, but have six zones: we take the middle.
    Country { code: "us", phone: "1", names: &["сша", "америка", "usa", "us", "united states", "united states of america"], zone: "America/Chicago" },
    Country { code: "ca", phone: "", names: &["канада", "canada"], zone: "America/Toronto" },
    Country { code: "mx", phone: "52", names: &["мексика", "mexico"], zone: "America/Mexico_City" },
    Country { code: "br", phone: "55", names: &["бразилия", "brazil", "brasil"], zone: "America/Sao_Paulo" },
    Country { code: "ar", phone: "54", names: &["аргентина", "argentina"], zone: "America/Argentina/Buenos_Aires" },
    Country { code: "cl", phone: "56", names: &["чили", "chile"], zone: "America/Santiago" },
    Country { code: "za", phone: "27", names: &["юар", "south africa"], zone: "Africa/Johannesburg" },
    Country { code: "eg", phone: "20", names: &["египет", "egypt"], zone: "Africa/Cairo" },
];

/// Country domains used as ordinary ones: they must not be guessed by.
const LOOSE_DOMAINS: &[&str] = &["io", "ai", "co", "me", "tv", "cc", "ly", "fm", "to", "gg", "sh", "so", "is", "us"];

/// Cities as they are written in lists, in Russian and in English.
const CITIES: &[(&str, &str)] = &[
    ("москва", "Europe/Moscow"), ("moscow", "Europe/Moscow"), ("санкт-петербург", "Europe/Moscow"), ("петербург", "Europe/Moscow"),
    ("спб", "Europe/Moscow"), ("saint petersburg", "Europe/Moscow"), ("st. petersburg", "Europe/Moscow"), ("казань", "Europe/Moscow"),
    ("нижний новгород", "Europe/Moscow"), ("ростов-на-дону", "Europe/Moscow"), ("краснодар", "Europe/Moscow"), ("воронеж", "Europe/Moscow"),
    ("сочи", "Europe/Moscow"), ("калининград", "Europe/Kaliningrad"), ("kaliningrad", "Europe/Kaliningrad"), ("самара", "Europe/Samara"),
    ("samara", "Europe/Samara"), ("ижевск", "Europe/Samara"), ("волгоград", "Europe/Volgograd"), ("саратов", "Europe/Saratov"),
    ("екатеринбург", "Asia/Yekaterinburg"), ("yekaterinburg", "Asia/Yekaterinburg"), ("челябинск", "Asia/Yekaterinburg"),
    ("уфа", "Asia/Yekaterinburg"), ("пермь", "Asia/Yekaterinburg"), ("тюмень", "Asia/Yekaterinburg"), ("омск", "Asia/Omsk"),
    ("новосибирск", "Asia/Novosibirsk"), ("novosibirsk", "Asia/Novosibirsk"), ("томск", "Asia/Tomsk"), ("барнаул", "Asia/Barnaul"),
    ("кемерово", "Asia/Novokuznetsk"), ("красноярск", "Asia/Krasnoyarsk"), ("krasnoyarsk", "Asia/Krasnoyarsk"), ("иркутск", "Asia/Irkutsk"),
    ("irkutsk", "Asia/Irkutsk"), ("якутск", "Asia/Yakutsk"), ("хабаровск", "Asia/Vladivostok"), ("владивосток", "Asia/Vladivostok"),
    ("vladivostok", "Asia/Vladivostok"), ("минск", "Europe/Minsk"), ("minsk", "Europe/Minsk"), ("киев", "Europe/Kyiv"), ("kyiv", "Europe/Kyiv"),
    ("kiev", "Europe/Kyiv"), ("алматы", "Asia/Almaty"), ("almaty", "Asia/Almaty"), ("астана", "Asia/Almaty"), ("astana", "Asia/Almaty"),
    ("ташкент", "Asia/Tashkent"), ("tashkent", "Asia/Tashkent"), ("ереван", "Asia/Yerevan"), ("yerevan", "Asia/Yerevan"),
    ("тбилиси", "Asia/Tbilisi"), ("tbilisi", "Asia/Tbilisi"), ("баку", "Asia/Baku"), ("baku", "Asia/Baku"),
    ("лондон", "Europe/London"), ("london", "Europe/London"), ("париж", "Europe/Paris"), ("paris", "Europe/Paris"),
    ("берлин", "Europe/Berlin"), ("berlin", "Europe/Berlin"), ("мюнхен", "Europe/Berlin"), ("munich", "Europe/Berlin"),
    ("гамбург", "Europe/Berlin"), ("hamburg", "Europe/Berlin"), ("франкфурт", "Europe/Berlin"), ("frankfurt", "Europe/Berlin"),
    ("амстердам", "Europe/Amsterdam"), ("amsterdam", "Europe/Amsterdam"), ("мадрид", "Europe/Madrid"), ("madrid", "Europe/Madrid"),
    ("барселона", "Europe/Madrid"), ("barcelona", "Europe/Madrid"), ("рим", "Europe/Rome"), ("rome", "Europe/Rome"),
    ("милан", "Europe/Rome"), ("milan", "Europe/Rome"), ("вена", "Europe/Vienna"), ("vienna", "Europe/Vienna"),
    ("цюрих", "Europe/Zurich"), ("zurich", "Europe/Zurich"), ("женева", "Europe/Zurich"), ("geneva", "Europe/Zurich"),
    ("варшава", "Europe/Warsaw"), ("warsaw", "Europe/Warsaw"), ("прага", "Europe/Prague"), ("prague", "Europe/Prague"),
    ("стокгольм", "Europe/Stockholm"), ("stockholm", "Europe/Stockholm"), ("хельсинки", "Europe/Helsinki"), ("helsinki", "Europe/Helsinki"),
    ("лиссабон", "Europe/Lisbon"), ("lisbon", "Europe/Lisbon"), ("дублин", "Europe/Dublin"), ("dublin", "Europe/Dublin"),
    ("стамбул", "Europe/Istanbul"), ("istanbul", "Europe/Istanbul"), ("тель-авив", "Asia/Jerusalem"), ("tel aviv", "Asia/Jerusalem"),
    ("дубай", "Asia/Dubai"), ("dubai", "Asia/Dubai"), ("абу-даби", "Asia/Dubai"), ("abu dhabi", "Asia/Dubai"),
    ("дели", "Asia/Kolkata"), ("delhi", "Asia/Kolkata"), ("мумбаи", "Asia/Kolkata"), ("mumbai", "Asia/Kolkata"),
    ("бангалор", "Asia/Kolkata"), ("bangalore", "Asia/Kolkata"), ("bengaluru", "Asia/Kolkata"), ("пекин", "Asia/Shanghai"),
    ("beijing", "Asia/Shanghai"), ("шанхай", "Asia/Shanghai"), ("shanghai", "Asia/Shanghai"), ("шэньчжэнь", "Asia/Shanghai"),
    ("shenzhen", "Asia/Shanghai"), ("гонконг", "Asia/Hong_Kong"), ("hong kong", "Asia/Hong_Kong"), ("токио", "Asia/Tokyo"),
    ("tokyo", "Asia/Tokyo"), ("сеул", "Asia/Seoul"), ("seoul", "Asia/Seoul"), ("сингапур", "Asia/Singapore"), ("singapore", "Asia/Singapore"),
    ("бангкок", "Asia/Bangkok"), ("bangkok", "Asia/Bangkok"), ("сидней", "Australia/Sydney"), ("sydney", "Australia/Sydney"),
    ("мельбурн", "Australia/Melbourne"), ("melbourne", "Australia/Melbourne"), ("перт", "Australia/Perth"), ("perth", "Australia/Perth"),
    ("окленд", "Pacific/Auckland"), ("auckland", "Pacific/Auckland"),
    ("нью-йорк", "America/New_York"), ("new york", "America/New_York"), ("nyc", "America/New_York"), ("бостон", "America/New_York"),
    ("boston", "America/New_York"), ("вашингтон", "America/New_York"), ("washington", "America/New_York"), ("майами", "America/New_York"),
    ("miami", "America/New_York"), ("атланта", "America/New_York"), ("atlanta", "America/New_York"), ("торонто", "America/Toronto"),
    ("toronto", "America/Toronto"), ("монреаль", "America/Toronto"), ("montreal", "America/Toronto"), ("чикаго", "America/Chicago"),
    ("chicago", "America/Chicago"), ("даллас", "America/Chicago"), ("dallas", "America/Chicago"), ("хьюстон", "America/Chicago"),
    ("houston", "America/Chicago"), ("остин", "America/Chicago"), ("austin", "America/Chicago"), ("денвер", "America/Denver"),
    ("denver", "America/Denver"), ("финикс", "America/Phoenix"), ("phoenix", "America/Phoenix"), ("лос-анджелес", "America/Los_Angeles"),
    ("los angeles", "America/Los_Angeles"), ("сан-франциско", "America/Los_Angeles"), ("san francisco", "America/Los_Angeles"),
    ("сиэтл", "America/Los_Angeles"), ("seattle", "America/Los_Angeles"), ("сан-диего", "America/Los_Angeles"), ("san diego", "America/Los_Angeles"),
    ("ванкувер", "America/Vancouver"), ("vancouver", "America/Vancouver"), ("мехико", "America/Mexico_City"), ("mexico city", "America/Mexico_City"),
    ("сан-паулу", "America/Sao_Paulo"), ("sao paulo", "America/Sao_Paulo"), ("são paulo", "America/Sao_Paulo"),
    ("буэнос-айрес", "America/Argentina/Buenos_Aires"), ("buenos aires", "America/Argentina/Buenos_Aires"),
];

/// Common zone abbreviations: lists write them this way too.
const SHORT: &[(&str, &str)] = &[
    ("msk", "Europe/Moscow"), ("мск", "Europe/Moscow"), ("cet", "Europe/Berlin"), ("cest", "Europe/Berlin"), ("eet", "Europe/Helsinki"),
    ("gmt", "Etc/GMT"), ("utc", "Etc/GMT"), ("bst", "Europe/London"), ("est", "America/New_York"), ("edt", "America/New_York"),
    ("et", "America/New_York"), ("cst", "America/Chicago"), ("cdt", "America/Chicago"), ("ct", "America/Chicago"),
    ("mst", "America/Denver"), ("mdt", "America/Denver"), ("pst", "America/Los_Angeles"), ("pdt", "America/Los_Angeles"),
    ("pt", "America/Los_Angeles"), ("ist", "Asia/Kolkata"), ("jst", "Asia/Tokyo"),
];

fn zone(name: &str) -> Option<Tz> {
    name.parse().ok()
}

/// A zone named in words: a name from the zone database ("Europe/Berlin"),
/// an abbreviation ("MSK", "CET") or an offset ("UTC+3", "GMT-5", "+03:00",
/// "MSK+2" in Russian letters). Offsets are whole hours only: we have no other zones, and
/// half an hour makes no difference for an email.
pub fn parse(raw: &str) -> Option<Tz> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(found) = zone(text) {
        return Some(found);
    }
    let lower = text.to_lowercase().replace(' ', "");
    if let Some((_, name)) = SHORT.iter().find(|(short, _)| *short == lower) {
        return zone(name);
    }
    // An offset: from Greenwich or from Moscow.
    let (base, rest) = if let Some(rest) = lower.strip_prefix("utc").or_else(|| lower.strip_prefix("gmt")) {
        (0, rest)
    } else if let Some(rest) = lower.strip_prefix("msk").or_else(|| lower.strip_prefix("мск")) {
        (3, rest)
    } else {
        (0, lower.as_str())
    };
    let sign = match rest.chars().next()? {
        '+' => 1,
        '-' | '−' | '–' => -1,
        _ => return None,
    };
    let digits: String = rest.chars().skip(1).take_while(char::is_ascii_digit).collect();
    let hours: i32 = digits.parse().ok()?;
    let shift = base + sign * hours;
    if !(-12..=14).contains(&shift) {
        return None;
    }
    // In "Etc/GMT±N" zones the sign is reversed: "Etc/GMT-3" is UTC+3.
    zone(&match shift {
        0 => "Etc/GMT".to_string(),
        shift if shift > 0 => format!("Etc/GMT-{shift}"),
        shift => format!("Etc/GMT+{}", -shift),
    })
}

fn tidy(raw: &str) -> String {
    raw.trim().to_lowercase().replace('ё', "е").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn city(raw: &str) -> Option<Tz> {
    let name = tidy(raw);
    // "Berlin, Germany": the city stands first.
    let first = name.split(',').next().unwrap_or_default().trim().trim_start_matches("г. ").trim_start_matches("г.").trim();
    CITIES.iter().find(|(known, _)| *known == first).and_then(|(_, name)| zone(name))
}

fn country(raw: &str) -> Option<Tz> {
    let name = tidy(raw);
    if name.is_empty() {
        return None;
    }
    COUNTRIES.iter().find(|country| country.code == name || country.names.contains(&name.as_str())).and_then(|country| zone(country.zone))
}

fn phone(raw: &str) -> Option<Tz> {
    let text = raw.trim();
    // Without a plus the number is local, and whose it is cannot be known.
    if !text.starts_with('+') {
        return None;
    }
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    // The longest matching code: Kazakhstan's "77" before Russia's "7".
    COUNTRIES
        .iter()
        .filter(|country| !country.phone.is_empty() && digits.starts_with(country.phone))
        .max_by_key(|country| country.phone.len())
        .and_then(|country| zone(country.zone))
}

fn domain(host: &str) -> Option<Tz> {
    let host = host.trim().trim_end_matches('.').to_lowercase();
    let last = host.rsplit('.').next()?;
    if last == "рф" || last == "xn--p1ai" || last == "su" {
        return zone("Europe/Moscow");
    }
    if last.len() != 2 || LOOSE_DOMAINS.contains(&last) {
        return None;
    }
    COUNTRIES.iter().find(|country| country.code == last).and_then(|country| zone(country.zone))
}

/// The list fields we look in: names as they are written in spreadsheets.
const ZONE_FIELDS: [&str; 6] = ["timezone", "tz", "time zone", "пояс", "часовой пояс", "зона"];
const CITY_FIELDS: [&str; 4] = ["город", "city", "town", "location"];
const COUNTRY_FIELDS: [&str; 2] = ["страна", "country"];
const PHONE_FIELDS: [&str; 5] = ["телефон", "phone", "mobile", "мобильный", "tel"];

/// The recipient's zone from what is known about them: `fields` are the custom fields from
/// the list, `email` and `site` are their address and site. `None` means nothing
/// told us, and the email will go by the campaign's hours.
pub fn guess(fields: &serde_json::Map<String, serde_json::Value>, email: &str, site: &str) -> Option<(Tz, Source)> {
    let field = |names: &[&str]| {
        fields.iter().find(|(key, _)| names.contains(&key.trim().to_lowercase().as_str())).and_then(|(_, value)| value.as_str()).unwrap_or_default().to_string()
    };
    if let Some(found) = named(fields) {
        return Some((found, Source::Named));
    }
    // A "city" field may hold both "Berlin" and "Germany": we try both readings.
    let place = field(&CITY_FIELDS);
    if let Some(found) = city(&place) {
        return Some((found, Source::City));
    }
    if let Some(found) = country(&field(&COUNTRY_FIELDS)).or_else(|| country(&place)) {
        return Some((found, Source::Country));
    }
    if let Some(found) = phone(&field(&PHONE_FIELDS)) {
        return Some((found, Source::Phone));
    }
    let host = email.rsplit_once('@').map(|(_, host)| host).unwrap_or_default();
    domain(host).or_else(|| domain(site)).map(|found| (found, Source::Domain))
}

/// A zone named in the list by the person themselves: it is always trusted.
pub fn named(fields: &serde_json::Map<String, serde_json::Value>) -> Option<Tz> {
    fields.iter().filter(|(key, _)| ZONE_FIELDS.contains(&key.trim().to_lowercase().as_str())).filter_map(|(_, value)| value.as_str()).find_map(parse)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(pairs: &[(&str, &str)], email: &str) -> Option<(String, Source)> {
        let fields: serde_json::Map<String, serde_json::Value> = pairs.iter().map(|(key, value)| (key.to_string(), serde_json::Value::String(value.to_string()))).collect();
        guess(&fields, email, "").map(|(zone, source)| (zone.name().to_string(), source))
    }

    #[test]
    fn a_zone_is_named_by_name_abbreviation_and_offset() {
        let name = |raw: &str| parse(raw).map(|zone| zone.name().to_string());
        assert_eq!(name("Europe/Berlin").as_deref(), Some("Europe/Berlin"));
        assert_eq!(name(" msk ").as_deref(), Some("Europe/Moscow"));
        assert_eq!(name("МСК+2").as_deref(), Some("Etc/GMT-5"));
        assert_eq!(name("UTC+3").as_deref(), Some("Etc/GMT-3"));
        assert_eq!(name("GMT-5").as_deref(), Some("Etc/GMT+5"));
        assert_eq!(name("+03:00").as_deref(), Some("Etc/GMT-3"));
        assert_eq!(name("utc").as_deref(), Some("Etc/GMT"));
        assert_eq!(name("PST").as_deref(), Some("America/Los_Angeles"));
        // Garbage and an impossible offset are not a zone.
        assert_eq!(name("after lunch"), None);
        assert_eq!(name("UTC+40"), None);
        assert_eq!(name(""), None);
    }

    #[test]
    fn the_zone_comes_from_the_most_reliable_known_thing() {
        // Named in the list: it outranks everything else.
        assert_eq!(of(&[("Timezone", "Asia/Tokyo"), ("city", "Berlin")], "a@firm.de"), Some(("Asia/Tokyo".into(), Source::Named)));
        // The city outranks the country, the country the phone, the phone the domain.
        assert_eq!(of(&[("City", "Novosibirsk"), ("country", "Russia")], "a@firm.com"), Some(("Asia/Novosibirsk".into(), Source::City)));
        assert_eq!(of(&[("city", "Berlin, Germany")], "a@firm.com"), Some(("Europe/Berlin".into(), Source::City)));
        assert_eq!(of(&[("Country", "Germany"), ("phone", "+7 900 000-00-00")], "a@firm.com"), Some(("Europe/Berlin".into(), Source::Country)));
        assert_eq!(of(&[("phone", "+7 (701) 000-00-00")], "a@firm.com"), Some(("Asia/Almaty".into(), Source::Phone)));
        assert_eq!(of(&[("phone", "+7 900 000-00-00")], "a@firm.com"), Some(("Europe/Moscow".into(), Source::Phone)));
        assert_eq!(of(&[], "a@firm.de"), Some(("Europe/Berlin".into(), Source::Domain)));
        // A country was written in the "city" field: understood too.
        assert_eq!(of(&[("city", "France")], "a@firm.com"), Some(("Europe/Paris".into(), Source::Country)));
        // A number without a plus is local: whose it is cannot be known.
        assert_eq!(of(&[("phone", "8 900 000-00-00")], "a@firm.com"), None);
    }

    #[test]
    fn the_zone_is_not_guessed_by_a_generic_domain() {
        for address in ["a@gmail.com", "a@startup.io", "a@lab.ai", "a@shop.co", "a@firm.org", "a@x.us", ""] {
            assert_eq!(of(&[], address), None, "{address}");
        }
        assert_eq!(of(&[], "a@firm.co.uk"), Some(("Europe/London".into(), Source::Domain)));
        assert_eq!(of(&[], "a@фирма.рф"), Some(("Europe/Moscow".into(), Source::Domain)));
        // The recipient's site says the same as the address would.
        let empty = serde_json::Map::new();
        assert_eq!(guess(&empty, "a@gmail.com", "blog.fr").map(|(zone, source)| (zone.name().to_string(), source)), Some(("Europe/Paris".into(), Source::Domain)));
    }

    #[test]
    fn every_country_and_every_city_leads_to_a_real_zone() {
        for country in COUNTRIES {
            assert!(zone(country.zone).is_some(), "{}", country.code);
        }
        for (name, zone_name) in CITIES {
            assert!(zone(zone_name).is_some(), "{name}");
            assert_eq!(*name, tidy(name), "{name}: the city name must already be normalised");
        }
        for (short, zone_name) in SHORT {
            assert!(zone(zone_name).is_some(), "{short}");
        }
    }
}
