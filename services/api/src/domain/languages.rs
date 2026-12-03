pub fn normalize_language(input: Option<&str>) -> Option<String> {
    let raw = input?.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_lowercase();
    let primary = lower.split(['-', '_']).next().unwrap_or(&lower);

    match primary {
        "en" | "eng" | "english" => Some("en".to_owned()),
        "it" | "ita" | "italian" | "italiano" => Some("it".to_owned()),
        "es" | "spa" | "spanish" | "espanol" | "castellano" => Some("es".to_owned()),
        "fr" | "fra" | "fre" | "french" | "francais" => Some("fr".to_owned()),
        "de" | "deu" | "ger" | "german" | "deutsch" => Some("de".to_owned()),
        "pt" | "por" | "portuguese" | "portugues" => Some("pt".to_owned()),
        "nl" | "nld" | "dut" | "dutch" | "nederlands" | "flemish" => Some("nl".to_owned()),
        "ru" | "rus" | "russian" => Some("ru".to_owned()),
        "ja" | "jpn" | "japanese" => Some("ja".to_owned()),
        "zh" | "zho" | "chi" | "chinese" | "mandarin" | "cantonese" => Some("zh".to_owned()),
        "ko" | "kor" | "korean" => Some("ko".to_owned()),
        "pl" | "pol" | "polish" | "polski" => Some("pl".to_owned()),
        "sv" | "swe" | "swedish" | "svenska" => Some("sv".to_owned()),
        "da" | "dan" | "danish" | "dansk" => Some("da".to_owned()),
        "no" | "nor" | "nb" | "nn" | "norwegian" | "norsk" => Some("no".to_owned()),
        "fi" | "fin" | "finnish" | "suomi" => Some("fi".to_owned()),
        "hu" | "hun" | "hungarian" | "magyar" => Some("hu".to_owned()),
        "ar" | "ara" | "arabic" => Some("ar".to_owned()),
        "hi" | "hin" | "hindi" => Some("hi".to_owned()),
        "tr" | "tur" | "turkish" => Some("tr".to_owned()),
        "uk" | "ukr" | "ukrainian" => Some("uk".to_owned()),
        "cs" | "ces" | "cze" | "czech" => Some("cs".to_owned()),
        "el" | "ell" | "gre" | "greek" => Some("el".to_owned()),
        "he" | "heb" | "hebrew" => Some("he".to_owned()),
        "ro" | "ron" | "rum" | "romanian" => Some("ro".to_owned()),
        "fa" | "fas" | "per" | "persian" | "farsi" => Some("fa".to_owned()),
        _ if primary.len() == 2 && primary.bytes().all(|b| b.is_ascii_lowercase()) => Some(primary.to_owned()),
        _ => None,
    }
}

pub fn detect_language(text: &str) -> Option<String> {
    if text.trim().len() < 40 {
        return None;
    }
    let info = whatlang::detect(text)?;
    if !info.is_reliable() {
        return None;
    }
    let code = match info.lang() {
        whatlang::Lang::Eng => "en",
        whatlang::Lang::Ita => "it",
        whatlang::Lang::Spa => "es",
        whatlang::Lang::Fra => "fr",
        whatlang::Lang::Deu => "de",
        whatlang::Lang::Por => "pt",
        whatlang::Lang::Nld => "nl",
        whatlang::Lang::Rus => "ru",
        whatlang::Lang::Jpn => "ja",
        whatlang::Lang::Cmn => "zh",
        whatlang::Lang::Kor => "ko",
        whatlang::Lang::Pol => "pl",
        whatlang::Lang::Swe => "sv",
        whatlang::Lang::Dan => "da",
        whatlang::Lang::Nob => "no",
        whatlang::Lang::Fin => "fi",
        whatlang::Lang::Hun => "hu",
        whatlang::Lang::Ara => "ar",
        whatlang::Lang::Hin => "hi",
        whatlang::Lang::Tur => "tr",
        whatlang::Lang::Ukr => "uk",
        whatlang::Lang::Ces => "cs",
        whatlang::Lang::Ell => "el",
        whatlang::Lang::Heb => "he",
        whatlang::Lang::Ron => "ro",
        whatlang::Lang::Pes => "fa",
        _ => return None,
    };
    Some(code.to_owned())
}
