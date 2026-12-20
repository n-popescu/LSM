//! A Mac identity Apple's services accept: a serial number and main logic board (MLB) number in
//! Apple's own formats for the model OpenCore reports (iMac20,1). Apple Account sign-in and
//! iMessage check them; a random `C02` + hex serial fails sign-in ("verification failed",
//! `AKAnisetteError -8008` in the guest's `akd` log).
//!
//! Ported from macserial in acidanthera/OpenCorePkg (Utilities/macserial, BSD-3-Clause,
//! Copyright (c) 2018-2020 vit9696, (c) 2020 Matis Schotte): the 12-character serial
//! (location, year, week, line, model code) and the 17-character MLB with its base-34 checksum.

/// iMac20,1 in macserial's tables (modelinfo_autogen.h).
const LOCATION: &str = "C02";
const MODEL_CODES: &[&str] = &["PN5T", "PN5Y", "PN5X", "PN5W", "PN5V", "PN78", "PN7D", "PN77", "PN7C"];
const BOARD_CODES: &[&str] = &["PHC1", "PHCD"];
const YEARS: &[u32] = &[2020, 2021, 2022];

const BASE34: &[u8] = b"0123456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const YEAR_REVERSE: &[u8] = b"CDFGHJKLMNPQRSTVWXYZ";
const WEEK_REVERSE: &[u8] = b"0123456789CDFGHJKLMNPQRTVWX123456789CDFGHJKLMNPQRTVWXY";
const LINE_REPR_MAX: u32 = 1155;
const LINE_MAX: u32 = 3399;

const MLB_BLOCK1: &[&str] = &[
    "200", "600", "403", "404", "405", "303", "108", "207", "609", "501", "306", "102", "701", "301",
    "501", "101", "300", "130", "100", "270", "310", "902", "104", "401", "902", "500", "700", "802",
];
const MLB_BLOCK2: &[&str] = &["GU", "4N", "J9", "QX", "OP", "CD", "GU"];
const MLB_BLOCK3: &[&str] = &["1H", "1M", "AD", "1F", "A8", "UE", "JA", "JC", "8C", "CB", "FB"];

/// A fresh (serial, MLB) pair for an iMac20,1.
pub fn imac20_1() -> (String, String) {
    let rnd = || u32::from_str_radix(&crate::provider::random_hex(4), 16).unwrap_or(0);
    let pick = |v: u32, n: usize| v as usize % n;
    let year = YEARS[pick(rnd(), YEARS.len())];
    // Weeks 1..=52 (macserial leaves out the rare 53rd).
    let week = 1 + rnd() % 52;
    let line = rnd() % (LINE_MAX + 1);
    let model = MODEL_CODES[pick(rnd(), MODEL_CODES.len())];
    let serial = serial(year, week, line, model);
    loop {
        let (b1, b2, b3) = (MLB_BLOCK1[pick(rnd(), MLB_BLOCK1.len())], MLB_BLOCK2[pick(rnd(), MLB_BLOCK2.len())], MLB_BLOCK3[pick(rnd(), MLB_BLOCK3.len())]);
        let board = BOARD_CODES[pick(rnd(), BOARD_CODES.len())];
        let mlb = mlb(&serial, b1, b2, board, b3);
        if mlb_checksum_ok(&mlb) { return (serial, mlb); }
    }
}

/// The serial for production `year` (2020..=2029), `week` (1..=53), production `line` (0..=3399).
fn serial(year: u32, week: u32, line: u32, model: &str) -> String {
    let base = if year >= 2020 { 2020 } else { 2010 };
    let y = YEAR_REVERSE[((year - base) * 2 + u32::from(week >= 27)) as usize] as char;
    let w = WEEK_REVERSE[week as usize] as char;
    let rmin = if line > LINE_REPR_MAX { (line - LINE_REPR_MAX).div_ceil(68) } else { 0 };
    let rest = line - rmin * 68;
    let l: String = [rmin, rest / 34, rest % 34].iter().map(|&i| BASE34[i as usize] as char).collect();
    format!("{LOCATION}{y}{w}{l}{model}")
}

/// The MLB for `serial`: its location, the year digit and week before it, then the blocks.
fn mlb(serial: &str, b1: &str, b2: &str, board: &str, b3: &str) -> String {
    let s = serial.as_bytes();
    let (sy, sw) = (s[3], s[4]);
    let mut year = YEAR_REVERSE.iter().position(|&c| c == sy).map_or(0, |i| i as u32 / 2);
    let mut week = if b"DGJLNQSVXZ".contains(&sy) { 27 } else { 0 };
    if let Some(i) = b"123456789CDFGHJKLMNPQRSTVWXYZ".iter().position(|&c| c == sw) { week += i as u32 + 1; }
    week -= 1;
    if week == 0 {
        week = 53;
        year = if year == 0 { 9 } else { year - 1 };
    }
    format!("{}{year}{week:02}{b1}{b2}{board}{b3}", &serial[..3])
}

/// Apple's MLB check: base-34 digit values, weighted 3 and 1 alternately, sum to a multiple of 34.
fn mlb_checksum_ok(mlb: &str) -> bool {
    let len = mlb.len();
    let mut sum = 0usize;
    for (i, c) in mlb.bytes().enumerate() {
        let Some(j) = BASE34.iter().position(|&a| a == c) else { return false };
        sum += (if (i & 1) == (len & 1) { 3 } else { 1 }) * j;
    }
    sum.is_multiple_of(34)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_identity_is_well_formed() {
        for _ in 0..200 {
            let (s, m) = imac20_1();
            assert_eq!(s.len(), 12, "{s}");
            assert!(s.starts_with("C02") && MODEL_CODES.contains(&&s[8..]), "{s}");
            // 2020..=2022: the year letters C D F G H J.
            assert!(b"CDFGHJ".contains(&s.as_bytes()[3]), "{s}");
            assert!(s.bytes().all(|c| BASE34.contains(&c)), "{s}");
            assert_eq!(m.len(), 17, "{m}");
            assert!(m.starts_with("C02") && mlb_checksum_ok(&m), "{m}");
            assert!(BOARD_CODES.contains(&&m[11..15]), "{m}");
        }
    }

    #[test]
    fn serial_fields() {
        // macserial's iMac20,1 sample C02D38RCPN5T is 2020 week 29 (D: the year's second half,
        // which starts at 26; 3: 26 + 3); its line is written non-minimally, so a canonical one here.
        assert_eq!(serial(2020, 29, line_of("0RC"), "PN5T"), "C02D30RCPN5T");
        assert_eq!(serial(2020, 30, line_of("8RC"), "PN5T").len(), 12);
        assert_eq!(&serial(2020, 29, 0, "PN5T")[3..5], "D3");
        assert_eq!(&serial(2021, 1, 0, "PN5T")[3..5], "F1");
    }

    fn line_of(l: &str) -> u32 {
        let v: Vec<u32> = l.bytes().map(|c| BASE34.iter().position(|&a| a == c).unwrap() as u32).collect();
        v[0] * 68 + v[1] * 34 + v[2]
    }

    #[test]
    fn mlb_dates_follow_the_serial() {
        // Week 3 of 2020 (C, 3): year digit 0, week 02 (macserial subtracts one).
        assert!(mlb("C02C38RCPN5T", "200", "GU", "PHC1", "1H").starts_with("C02002200GU"));
        // Week 1 rolls back to week 53 of the year before (2019 -> 9).
        assert!(mlb("C02C18RCPN5T", "200", "GU", "PHC1", "1H").starts_with("C02953"));
        assert!(!mlb_checksum_ok("C02002200GUPHC1I1"));
    }
}
