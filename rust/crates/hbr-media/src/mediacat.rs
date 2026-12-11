//! Pure, deterministic folder categorization for CRIWARE audio banks and USM movies
//! (ported 1:1 from `hbrip/mediacat.py`).

/// Map a CRIWARE bank name to its output category directory under `Sound/`.
///
/// Known semantic prefixes map to readable buckets (`Voice`, `Event`, `System`);
/// unknown alphabetic prefixes fall back to the raw leading ASCII prefix; names
/// without leading ASCII letters (e.g., hex-hashed orphan AWBs) map to `_misc`.
pub fn category_for_bank(name: &str) -> String {
    let prefix_len = name.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
    if prefix_len == 0 {
        return "_misc".to_string();
    }
    let prefix = &name[..prefix_len];
    match prefix {
        "VC" | "VP" | "VB" | "VSB" | "VSM" | "VO" => "Voice".to_string(),
        "AC" => "Event".to_string(),
        "SYSTEM" | "SY" | "SI" => "System".to_string(),
        _ if name.starts_with("ActivityAt") => "Event".to_string(),
        _ => prefix.to_string(),
    }
}

/// Map a USM movie stem to its output category directory under `Movie/`.
///
/// Strips trailing variant tokens (`top` and pure-digit suffixes) and classifies
/// keywords (`RegularLive`, `HomeNovel`, `Recollection`), localized builds
/// (`Localized/<lang>`), music videos (`MV`), and character codes (`Characters/<code>`).
pub fn category_for_movie(name: &str) -> String {
    let parts: Vec<&str> = name.split('_').collect();
    if parts.len() < 2 {
        return "_misc".to_string();
    }
    let mut tags: Vec<&str> = parts[1..].to_vec();
    while tags.len() > 1 {
        let last = *tags.last().unwrap();
        if last == "top" || (!last.is_empty() && last.bytes().all(|b| b.is_ascii_digit())) {
            tags.pop();
        } else {
            break;
        }
    }
    let tag = *tags.last().unwrap();
    match tag {
        "RegularLive" | "HomeNovel" | "Recollection" => tag.to_string(),
        "zhTW" | "ko" | "ja" | "en" | "zhCN" => format!("Localized/{tag}"),
        _ if is_mv_tag(tag) => "MV".to_string(),
        _ if is_character_code(tag) => format!("Characters/{tag}"),
        _ => "_misc".to_string(),
    }
}

fn is_mv_tag(tag: &str) -> bool {
    tag.strip_prefix("MV")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn is_character_code(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_uppercase()
        && bytes[1..].iter().all(|b| b.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bank_categories_match_python_spec() {
        assert_eq!(category_for_bank("VC_AC01_01"), "Voice");
        assert_eq!(category_for_bank("VP_0001"), "Voice");
        assert_eq!(category_for_bank("VSB_x"), "Voice");
        assert_eq!(category_for_bank("VB_01"), "Voice");
        assert_eq!(category_for_bank("VSM_01"), "Voice");
        assert_eq!(category_for_bank("VO_01"), "Voice");
        assert_eq!(category_for_bank("AC03_00"), "Event");
        assert_eq!(category_for_bank("ActivityAtGym_Morning"), "Event");
        assert_eq!(category_for_bank("SYSTEM_01"), "System");
        assert_eq!(category_for_bank("SY_01"), "System");
        assert_eq!(category_for_bank("SI_05"), "System");
        assert_eq!(category_for_bank("SB_12"), "SB");
        assert_eq!(category_for_bank("Sword_swing"), "Sword");
        assert_eq!(category_for_bank("0959476D41C843FF74E7EC94F860B20D"), "_misc");
        assert_eq!(category_for_bank("12345"), "_misc");
    }

    #[test]
    fn movie_categories_match_python_spec() {
        assert_eq!(category_for_movie("1001103_RKayamori"), "Characters/RKayamori");
        assert_eq!(category_for_movie("1234567_YIzumi"), "Characters/YIzumi");
        assert_eq!(category_for_movie("1001107_RKayamori_top"), "Characters/RKayamori");
        assert_eq!(category_for_movie("1001107_RKayamori_02_top"), "Characters/RKayamori");
        assert_eq!(category_for_movie("2000001_RegularLive"), "RegularLive");
        assert_eq!(category_for_movie("2000002_HomeNovel"), "HomeNovel");
        assert_eq!(category_for_movie("2000003_Recollection"), "Recollection");
        assert_eq!(category_for_movie("1001110_RKayamori_zhTW"), "Localized/zhTW");
        assert_eq!(category_for_movie("1001110_RKayamori_zhCN"), "Localized/zhCN");
        assert_eq!(category_for_movie("3000001_MV01"), "MV");
        assert_eq!(category_for_movie("1234567"), "_misc");
    }
}
