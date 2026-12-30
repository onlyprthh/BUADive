//! Hindi / Hinglish command phrases, mapped onto the English ones the local matchers already know.
//!
//! Roman Hindi shares the Latin alphabet with English, so — like `indonesian` — only a complete
//! known phrase, a verb-final pattern with a Hindi verb ("youtube kholo", "tab band karo",
//! "neeche scroll karo"), or a Hindi correction/hold opening matches. Everything else reaches
//! the model unchanged; only matchers use the translation, never the planner's copy of the words.
//! Devanagari forms of the same phrases are in the same tables, and the two scripts may mix
//! ("youtube खोलो").

/// Phrases that mean the same thing as a whole utterance (normalized: lowercase, no punctuation).
/// "band karo" alone is a stop; with an object ("tab band karo") the verb-final pattern below
/// turns it into "close tab", so the whole-phrase table is checked first.
const PHRASES: &[(&str, &[&str])] = &[
    ("stop", &[
        "ruko", "ruk jao", "rukjao", "ruk", "roko", "band karo", "band kar do", "bandh karo",
        "band kar", "bandh kar do",
        "bas karo", "bas", "stop karo", "stop kar do", "stop kijiye", "band kijiye",
        "band kar dijiye",
        "रुको", "रुक जाओ", "रोको", "बंद करो", "बंद कर दो", "बन्द करो", "बस करो", "बस",
    ]),
    ("cancel", &["cancel karo", "cancel kar do", "radd karo", "कैंसिल करो", "रद्द करो"]),
    ("stop everything", &[
        "sab band karo", "sab kuch band karo", "sab roko", "sab cancel karo",
        "सब बंद करो", "सब कुछ बंद करो", "सब रोको",
    ]),
    ("wait", &[
        "ek minute", "ek min", "ek second", "ek sec", "zara ruko", "jara ruko", "thoda ruko",
        "thora ruko", "thahro", "thairo", "hold karo", "hold kar", "ruko ek minute",
        "ek minute ruko", "ek second ruko", "ek sec ruko", "ek min ruko",
        "wait karo", "wait kar do", "wait kijiye", "thoda wait karo", "zara wait karo",
        "ek minute wait karo", "ek second wait karo", "ruko zara", "zara rukna", "rukna",
        "एक मिनट", "एक सेकंड", "ज़रा रुको", "जरा रुको", "थोड़ा रुको", "ठहरो", "होल्ड करो",
    ]),
    ("scratch that", &[
        "chhod do", "chhodo use", "chhod do use", "use chhod do", "woh chhod do", "wo chhod do",
        "छोड़ दो", "उसे छोड़ दो",
    ]),
    ("never mind", &["rehne do", "rehne de", "jaane do", "jane do", "रहने दो", "रहने दे", "जाने दो"]),
    ("no, the other one", &["nahi dusra wala", "nahin dusra wala", "नहीं दूसरा वाला"]),
    ("the other one", &["dusra wala", "दूसरा वाला"]),
    ("cancel previous task", &[
        "pichla kaam band karo", "pichhla kaam band karo", "pichla task cancel karo",
        "pichhla task cancel karo", "pehle wala kaam band karo",
        "पिछला काम बंद करो", "पिछला टास्क कैंसिल करो",
    ]),
    ("continue", &["aage badho", "jaari rakho", "continue karo", "chalu rakho", "आगे बढ़ो", "जारी रखो"]),
    // No bare "ha": it is an ambiguous fragment (see APPROVALS) and, with
    // urgent-repetition matching, English laughter ("ha ha") would read
    // as an affirmation.
    ("yes", &["haan", "han", "bilkul", "हां", "हां", "बिल्कुल"]),
    ("no", &["nahi", "nahin", "nhi", "na", "bilkul nahi", "kabhi nahi", "नहीं", "नही", "नहि", "ना", "बिल्कुल नहीं", "बिल्कुल नही", "कभी नहीं", "कभी नही"]),
    ("okay", &["theek hai", "thik hai", "theek", "ठीक है", "ठीक"]),
    ("go back", &["peeche jao", "peechhe jao", "wapas jao", "back karo", "पीछे जाओ", "वापस जाओ"]),
    ("go forward", &["aage jao", "forward karo", "आगे जाओ"]),
    ("refresh page", &["refresh karo", "page refresh karo", "रिफ्रेश करो"]),
    ("close tab", &[
        "tab band karo", "ye tab band karo", "yeh tab band karo", "is tab ko band karo",
        "टैब बंद करो", "ये टैब बंद करो",
    ]),
    ("new tab", &["naya tab kholo", "naya tab", "नया टैब खोलो", "नया टैब"]),
    ("next tab", &["agla tab", "agle tab par jao", "अगला टैब"]),
    ("previous tab", &["pichla tab", "pichhla tab", "pichhle tab par jao", "पिछला टैब"]),
    ("reopen closed tab", &["band tab wapas kholo", "closed tab kholo", "बंद टैब वापस खोलो"]),
    ("undo", &["undo karo", "wapas lo", "अनडू करो"]),
    ("redo", &["redo karo", "रीडू करो"]),
    ("copy", &["copy karo", "कॉपी करो"]),
    ("paste", &["paste karo", "पेस्ट करो"]),
    ("cut", &["cut karo", "कट करो"]),
    ("select all", &["sab select karo", "select all karo", "सब सेलेक्ट करो"]),
    ("save", &["save karo", "सेव करो"]),
    ("zoom in", &["zoom in karo", "ज़ूम इन करो"]),
    ("zoom out", &["zoom out karo", "ज़ूम आउट करो"]),
    ("press enter", &["enter dabao", "enter press karo", "एंटर दबाओ"]),
    ("press escape", &["escape dabao", "esc dabao", "एस्केप दबाओ"]),
    ("volume up", &["awaaz badhao", "awaz badhao", "volume badhao", "आवाज़ बढ़ाओ", "वॉल्यूम बढ़ाओ"]),
    ("volume down", &["awaaz kam karo", "awaz kam karo", "volume kam karo", "आवाज़ कम करो", "वॉल्यूम कम करो"]),
    ("mute", &["mute karo", "awaaz band karo", "awaz band karo", "म्यूट करो", "आवाज़ बंद करो"]),
    ("pause it", &["pause karo", "video pause karo", "video roko", "पॉज़ करो"]),
    ("play it", &["play karo", "video chalao", "प्ले करो"]),
    ("scroll down", &[
        "neeche scroll karo", "niche scroll karo", "scroll neeche karo", "neeche scroll kar do",
        "scroll down karo", "scroll down kar do", "neeche le jao", "aur neeche scroll karo",
        "neeche scroll karna hai", "scroll neeche kar do",
        "नीचे स्क्रॉल करो", "स्क्रॉल नीचे करो",
    ]),
    ("scroll down a bit", &[
        "thoda neeche scroll karo", "thora neeche scroll karo", "thoda sa neeche scroll karo",
        "thoda aur neeche scroll karo",
        "थोड़ा नीचे स्क्रॉल करो",
    ]),
    ("scroll up", &[
        "upar scroll karo", "uper scroll karo", "scroll upar karo", "scroll up karo",
        "scroll up kar do", "upar le jao", "aur upar scroll karo", "upar scroll kar do",
        "upar scroll karna hai", "scroll upar kar do",
        "ऊपर स्क्रॉल करो", "स्क्रॉल ऊपर करो",
    ]),
    ("scroll up a bit", &["thoda upar scroll karo", "thora upar scroll karo", "thoda aur upar scroll karo", "थोड़ा ऊपर स्क्रॉल करो"]),
    ("scroll left", &["baayein scroll karo", "bayein scroll karo", "left scroll karo", "बाएं स्क्रॉल करो"]),
    ("scroll right", &["daayein scroll karo", "dayein scroll karo", "right scroll karo", "दाएं स्क्रॉल करो"]),
    ("scroll to the top", &["sabse upar scroll karo", "upar tak scroll karo", "सबसे ऊपर स्क्रॉल करो"]),
    ("scroll to the bottom", &["sabse neeche scroll karo", "neeche tak scroll karo", "सबसे नीचे स्क्रॉल करो"]),
];

/// Openings that decide how the rest of the sentence relates to the running task. Longer first.
/// A correction opening ("nahi dusra wala …") keeps its payload: the steerer signals Hold on
/// the opening and the payload steers as the next revision.
const LEADS: &[(&str, &str)] = &[
    ("nahi dusra wala", "no, the other one"),
    ("nahin dusra wala", "no, the other one"),
    ("नही दूसरा वाला", "no, the other one"),
    ("नहीं दूसरा वाला", "no, the other one"),
    ("nahi dusra", "no, the other"),
    ("nahin dusra", "no, the other"),
    ("नही दूसरा", "no, the other"),
    ("नहीं दूसरा", "no, the other"),
    ("dusra wala", "the other one"),
    ("दूसरा वाला", "the other one"),
    ("mera matlab tha", "i meant"),
    ("मेरा मतलब था", "i meant"),
    ("mera matlab", "i mean"),
    ("मेरा मतलब", "i mean"),
    ("chhod do", "scratch that"),
    ("छोड़ दो", "scratch that"),
    ("rehne do", "never mind"),
    ("रहने दो", "never mind"),
    ("jaane do", "never mind"),
    ("जाने दो", "never mind"),
    ("ek minute", "wait"),
    ("एक मिनट", "wait"),
    ("ek second", "wait"),
    ("zara ruko", "wait"),
    ("ज़रा रुको", "wait"),
    ("thoda ruko", "wait"),
    ("थोड़ा रुको", "wait"),
    ("hold karo", "wait"),
    ("wait karo", "wait"),
    ("wait kar do", "wait"),
    ("ruko zara", "wait"),
    ("load hone tak", "while that loads"),
    ("jab tak load ho", "while that loads"),
    ("uske baad", "and then"),
    ("iske baad", "and then"),
    ("उसके बाद", "and then"),
    ("theek hai", "okay"),
    ("thik hai", "okay"),
    ("ठीक है", "okay"),
    ("phir", "then"),
    ("फिर", "then"),
    ("nahi", "no"),
    ("nahin", "no"),
    ("नही", "no"),
    ("नहीं", "no"),
];

/// Verb-final endings: "<target> kholo" / "<target> band karo" / "<target> par jao".
/// Hindi puts the verb last, so the target is everything before the ending.
const OPEN_ENDINGS: &[&str] = &[
    "kholna hai", "khol dijiye", "khol dijie", "khol do", "kholna", "kholiye", "kholo",
    "khol", "open kar do", "open karo", "open kar dijiye",
    "खोलना है", "खोल दीजिए", "खोल दो", "खोलना", "खोलिए", "खोलो", "खोल",
];
const CLOSE_ENDINGS: &[&str] = &[
    "band karna hai", "band kar dijiye", "band kar dijie", "bandh kar do", "band kar do",
    "band karna", "band kijiye", "band kijie", "band karo",
    "bandh karo", "band kar", "bandh kar", "close kar do", "close karo",
    "बंद करना है", "बंद कर दीजिए", "बंद कर दो", "बंद करना", "बंद कीजिए", "बंद करो",
    "बन्द करो", "बंद कर",
];
/// Hinglish verb-first code-switching: "kholo youtube", "band karo tab".
const OPEN_PREFIXES: &[&str] = &["khol do", "kholo", "open kar do", "open karo", "खोल दो", "खोलो"];
const CLOSE_PREFIXES: &[&str] = &[
    "bandh kar do", "band kar do", "band karo", "bandh karo", "close kar do", "close karo",
    "बंद कर दो", "बंद करो", "बन्द करो",
];
const SWITCH_ENDINGS: &[&str] = &[
    "par switch kar dijiye", "pe switch kar dijiye", "par switch kar do",
    "pe switch kar do", "par switch karo", "pe switch karo", "par switch kijiye",
    "pe switch kijiye", "par le chalo", "pe le chalo", "par le jao", "pe le jao",
    "par jao", "pe jao",
    "पर स्विच कर दीजिए", "पर स्विच कर दो", "पर स्विच करो", "पर ले चलो", "पर ले जाओ",
    "पर जाओ", "पे जाओ",
];

const TARGETS: &[(&str, &[&str])] = &[
    ("calculator", &["calculator", "कैलकुलेटर"]),
    ("notepad", &["notepad", "नोटपैड"]),
    ("settings", &["settings", "setting", "सेटिंग्स", "सेटिंग"]),
    ("browser", &["browser", "ब्राउज़र", "ब्राउजर"]),
    ("files", &["files", "फाइल्स"]),
    ("downloads", &["downloads", "डाउनलोड्स"]),
    ("desktop", &["desktop", "डेस्कटॉप"]),
    ("documents", &["documents", "डॉक्यूमेंट्स"]),
    ("pictures", &["pictures", "पिक्चर्स"]),
    ("videos", &["videos", "वीडियोस"]),
    ("music", &["music", "म्यूजिक"]),
    ("terminal", &["terminal", "टर्मिनल"]),
    ("paint", &["paint", "पेंट"]),
    ("explorer", &["explorer", "एक्सप्लोरर"]),
    ("gmail", &["gmail", "जीमेल"]),
    ("youtube", &["youtube", "यूट्यूब"]),
    ("chrome", &["chrome", "क्रोम"]),
    ("whatsapp", &["whatsapp", "व्हाट्सएप", "व्हाट्सअप"]),
    ("github", &["github", "गिटहब"]),
    ("spotify", &["spotify", "स्पॉटिफाई"]),
    ("discord", &["discord", "डिस्कॉर्ड"]),
    ("tradingview", &["tradingview", "ट्रेडिंगव्यू"]),
    ("telegram", &["telegram", "टेलीग्राम"]),
    ("instagram", &["instagram", "इंस्टाग्राम"]),
    ("netflix", &["netflix", "नेटफ्लिक्स"]),
    ("amazon", &["amazon", "अमेज़न"]),
    ("tab", &["tab", "टैब"]),
    ("window", &["window", "विंडो"]),
    ("camera", &["camera", "कैमरा"]),
    ("photos", &["photos", "फोटोज़"]),
    ("maps", &["maps", "मैप्स"]),
    ("drive", &["drive", "ड्राइव"]),
    ("docs", &["docs", "डॉक्स"]),
    ("sheets", &["sheets", "शीट्स"]),
    ("calendar", &["calendar", "कैलेंडर"]),
];

/// Strong conversational openers/closers that never change the command. "zara/thoda" are not
/// here: "zara ruko" is a hold, plain "ruko" is a stop.
const LEADING_FILLERS: &[&str] = &[
    "arre", "arey", "aray", "bhai", "yaar", "dekho", "suno", "achha", "accha", "acha",
    "please", "kripya", "haan", "han", "अरे", "भाई", "यार", "देखो", "सुनो", "अच्छा", "कृपया",
    "हां", "हां",
];
const TRAILING_FILLERS: &[&str] = &[
    "please", "na", "bhai", "yaar", "abhi", "प्लीज़", "ना", "भाई", "यार", "अभी",
];

const FILLERS: &[&str] = &[
    "arre", "arey", "aray", "bhai", "yaar", "dekho", "suno", "achha", "accha", "acha",
    "matlab", "zara", "jara", "thoda", "thora", "kripya", "haan", "han", "theek", "thik",
    "अरे", "भाई", "यार", "देखो", "सुनो", "अच्छा", "मतलब", "ज़रा", "जरा", "थोड़ा", "कृपया", "हां", "हां", "ठीक",
];

const WEAK_WORDS: &[&str] = &[
    "hai", "hain", "tha", "thi", "the", "ko", "ka", "ki", "ke", "mein", "me", "par", "pe",
    "se", "aur", "ya", "bhi", "hi", "toh", "main", "mujhe", "tum", "aap", "yeh", "ye", "woh",
    "wo", "is", "us", "iss", "uss", "kya", "kyun", "kaise", "kab", "kahan", "mera", "meri",
    "mere", "tumhara", "apna", "wala", "wali", "wale", "ek",
    "है", "हैं", "था", "थी", "को", "का", "की", "के", "में", "पर", "पे", "से", "और", "या",
    "भी", "ही", "तो", "मैं", "मुझे", "तुम", "आप", "यह", "ये", "वह", "वो", "इस", "उस",
    "क्या", "मेरा", "मेरी", "एक", "वाला", "वाली", "वाले",
];

/// Verbs that need an object before there is anything to do. Hindi is verb-final, so these
/// also mark an unfinished clause when they trail a filler ("zara kholo" — open what?).
const BARE_VERBS: &[&str] = &[
    "kholo", "khol", "karo", "kar", "band", "chalao", "likho", "bhejo", "dabao", "hatao",
    "dikhao", "banao", "lao", "kholiye", "kijiye", "dijiye", "rukna",
    "खोलो", "खोल", "करो", "कर", "बंद", "चलाओ", "लिखो", "भेजो", "दबाओ", "हटाओ", "दिखाओ", "बनाओ",
    "खोलिए", "कीजिए", "दीजिए",
];

/// Postpositions/conjunctions a clause cannot end on ("chrome par…", "youtube kholo aur…").
const DANGLING: &[&str] = &[
    "ko", "par", "pe", "ka", "ki", "ke", "mein", "me", "aur",
    "को", "पर", "पे", "का", "की", "के", "में", "और",
];

fn has_devanagari(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '\u{0900}'..='\u{097F}'))
}

/// Lowercases, drops punctuation (keeping the whole Devanagari block, vowel signs included),
/// and collapses whitespace: "Arre, YouTube kholo na!" -> "arre youtube kholo na".
pub fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        // Format controls carry no word boundary: ZWJ/ZWNJ inside a
        // conjunct ("क्\u{200d}ष"), variation selectors after emoji,
        // and bidi marks must vanish, not split the word in two. The
        // same holds for ZWSP, word joiner and soft hyphen, which
        // recognizers/keyboards also emit inside words.
        if matches!(
            ch,
            '\u{00ad}' | '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{fe0e}' | '\u{fe0f}'
                | '\u{feff}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        ) {
            continue;
        }
        // Fullwidth Latin/digits (IME output) and Devanagari digits
        // fold to ASCII, so one table form matches every keyboard.
        let ch = match ch {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch),
            '\u{0966}'..='\u{096f}' => char::from_u32('0' as u32 + ch as u32 - 0x0966).unwrap_or(ch),
            other => other,
        };
        // Canonical spellings, so the same word from different
        // recognizers/keyboards matches one table form: precomposed
        // nukta letters decompose to base + nukta (the table form),
        // chandrabindu folds to anusvara, and two-part vowel signs
        // (े + ा) fold to the single sign (ो).
        let ch = match ch {
            '\u{0958}' => { out.push('\u{0915}'); '\u{093c}' }
            '\u{0959}' => { out.push('\u{0916}'); '\u{093c}' }
            '\u{095a}' => { out.push('\u{0917}'); '\u{093c}' }
            '\u{095b}' => { out.push('\u{091c}'); '\u{093c}' }
            '\u{095c}' => { out.push('\u{0921}'); '\u{093c}' }
            '\u{095d}' => { out.push('\u{0922}'); '\u{093c}' }
            '\u{095e}' => { out.push('\u{092b}'); '\u{093c}' }
            '\u{095f}' => { out.push('\u{092f}'); '\u{093c}' }
            '\u{0901}' => '\u{0902}',
            '\u{093e}' if out.ends_with('\u{0947}') => {
                out.pop();
                '\u{094b}'
            }
            '\u{093e}' if out.ends_with('\u{0948}') => {
                out.pop();
                '\u{094c}'
            }
            other => other,
        };
        // The whole Devanagari block (vowel signs included), except the danda
        // sentence marks U+0964/U+0965, which are punctuation.
        if ch.is_alphanumeric()
            || (matches!(ch, '\u{0900}'..='\u{097F}') && !matches!(ch, '\u{0964}' | '\u{0965}'))
        {
            out.extend(ch.to_lowercase());
        } else if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out.trim_end().to_string()
}

fn lookup(table: &[(&'static str, &[&str])], text: &str) -> Option<&'static str> {
    table
        .iter()
        .find(|(_, forms)| forms.contains(&text))
        .map(|(english, _)| *english)
}

fn without_fillers(text: &str) -> String {
    let mut words: Vec<&str> = text.split_whitespace().collect();
    while words.len() > 1 && LEADING_FILLERS.contains(&words[0]) {
        words.remove(0);
    }
    while words.len() > 1 && TRAILING_FILLERS.contains(words.last().unwrap()) {
        words.pop();
    }
    words.join(" ")
}

/// The named target of a verb-final command: a known Hindi/Devanagari name, or a short ASCII
/// app/site name ("visual studio code kholo"). A target carrying Hindi grammar words is a
/// longer sentence, not a name, and stays with the model.
fn target(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some(known) = lookup(TARGETS, text) {
        return Some(known.into());
    }
    // The object postposition is grammar, not part of the name:
    // "tab ko band karo", "visual studio code ko kholo", "टैब को बंद करो".
    let candidate = text
        .strip_suffix(" ko")
        .or_else(|| text.strip_suffix(" को"))
        .unwrap_or(text);
    if let Some(known) = lookup(TARGETS, candidate) {
        return Some(known.into());
    }
    // A demonstrative/possessive before a known target names that target:
    // "ye wala tab", "is window ko", "mera chrome". Restricted to known
    // targets so a description ("ye wala gaana") stays with the model.
    let words: Vec<&str> = candidate.split_whitespace().collect();
    if words.len() >= 2
        && matches!(
            words[0],
            "ye" | "yeh" | "woh" | "wo" | "is" | "us" | "iss" | "uss" | "mera" | "meri"
                | "mere" | "apna" | "apni" | "यह" | "ये" | "वह" | "वो" | "इस" | "उस"
                | "मेरा" | "मेरी" | "अपना"
        )
    {
        let rest = if matches!(words[1], "wala" | "wali" | "wale" | "वाला" | "वाली" | "वाले") {
            words[2..].join(" ")
        } else {
            words[1..].join(" ")
        };
        if let Some(known) = lookup(TARGETS, &rest) {
            return Some(known.into());
        }
    }
    if words.is_empty() || words.len() > 4 {
        return None;
    }
    let plain_name = words.iter().all(|w| {
        w.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
            && !FILLERS.contains(w)
            && !WEAK_WORDS.contains(w)
            && !BARE_VERBS.contains(w)
            && !matches!(*w, "nahi" | "nahin" | "ruko" | "dusra" | "doosra" | "dusri"
                | "doosri" | "uske" | "iske" | "baad" | "phir" | "the" | "a" | "my"
                | "this" | "that" | "wapas" | "peeche" | "peechhe" | "aage" | "neeche"
                | "niche" | "upar" | "uper" | "baayein" | "bayein" | "daayein" | "dayein"
                | "वापस" | "पीछे" | "आगे" | "नीचे" | "ऊपर" | "दूसरा" | "दूसरी")
    });
    plain_name.then(|| candidate.to_owned())
}

/// "<target> <ending>" with the ending as whole trailing words.
fn verb_final(text: &str, endings: &[&str], english_verb: &str) -> Option<String> {
    for ending in endings {
        if let Some(head) = text.strip_suffix(ending) {
            // The ending must be whole trailing words: "youtubekholo" is one
            // unknown word, not "youtube" + "kholo".
            let Some(head) = head.strip_suffix(' ') else { continue };
            if !head.is_empty() && !head.ends_with(' ') {
                if let Some(name) = target(head) {
                    return Some(format!("{english_verb} {name}"));
                }
            }
        }
    }
    None
}

/// "<prefix> <target>" Hinglish verb-first form, prefix as whole leading words.
fn verb_first(text: &str, prefixes: &[&str], english_verb: &str) -> Option<String> {
    for prefix in prefixes {
        if let Some(rest) = text.strip_prefix(prefix) {
            let Some(rest) = rest.strip_prefix(' ') else { continue };
            if !rest.is_empty() && !rest.starts_with(' ') {
                if let Some(name) = target(rest) {
                    return Some(format!("{english_verb} {name}"));
                }
            }
        }
    }
    None
}

/// A complete known phrase, with conversational fillers stripped, or the
/// same complete phrase repeated for urgency ("ruko ruko",
/// "tab band karo tab band karo" is one command said twice).
fn exact_phrase(clean: &str) -> Option<String> {
    if let Some(english) = lookup(PHRASES, clean) {
        return Some(english.into());
    }
    let text = without_fillers(clean);
    if let Some(english) = lookup(PHRASES, &text) {
        return Some(english.into());
    }
    if timed_wait(&text) {
        return Some("wait".into());
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if let Some(unit) = repeated_unit(&words) {
        let chunk = unit.join(" ");
        if let Some(english) = lookup(PHRASES, &chunk) {
            return Some(english.into());
        }
        // A repeated verb-final command counts too, but a repeated
        // negated/reported one is still not an instruction.
        if !is_negated_or_reported(&chunk) {
            if let Some(english) = verb_patterns(&chunk) {
                return Some(english);
            }
        }
    }
    None
}

/// A whole-utterance timed hold: "<n> minute/second [ruko]" or
/// "ruko <n> minute", in digits (any script, folded by `normalize`)
/// or Hindi number words. The table only spelled "ek …"; STT writes
/// "1 minute ruko" / "१ मिनट रुको" just as often, and any count is
/// the same hold. Whole utterance only, so a duration inside a longer
/// sentence ("5 minute ka video dikhao") stays with the model.
fn timed_wait(text: &str) -> bool {
    let words: Vec<&str> = text.split_whitespace().collect();
    let is_count = |w: &str| {
        (!w.is_empty() && w.bytes().all(|b| b.is_ascii_digit()))
            || matches!(
                w,
                "ek" | "do" | "teen" | "chaar" | "char" | "paanch" | "panch"
                    | "एक" | "दो" | "तीन" | "चार" | "पांच" | "पाँच"
            )
    };
    let is_unit = |w: &str| {
        matches!(
            w,
            "minute" | "minutes" | "min" | "second" | "seconds" | "sec" | "secs"
                | "मिनट" | "सेकंड" | "सेकण्ड"
        )
    };
    let is_hold = |w: &str| matches!(w, "ruko" | "ruk" | "रुको" | "रुक");
    match words.as_slice() {
        [n, unit] => is_count(n) && is_unit(unit),
        [a, b, c] => {
            (is_count(a) && is_unit(b) && is_hold(c))
                || (is_hold(a) && is_count(b) && is_unit(c))
        }
        _ => false,
    }
}

/// The smallest unit a word sequence repeats verbatim, at any count:
/// "ruko ruko ruko ruko" is one stop said four times, not a new
/// sentence. (The old 2-or-3-repeats check missed four-plus.)
fn repeated_unit<'a>(words: &'a [&'a str]) -> Option<&'a [&'a str]> {
    (1..=words.len() / 2).find_map(|unit_len| {
        (words.len() % unit_len == 0
            && words
                .chunks_exact(unit_len)
                .all(|chunk| chunk == &words[..unit_len]))
        .then_some(&words[..unit_len])
    })
}

/// Negation that turns a command into its opposite: "youtube mat kholo",
/// "tab band na karo", "kabhi band karo", "youtube nahi kholo". A trailing
/// "na"/"ना" is the urging particle ("youtube kholo na" = open it, please),
/// not negation, so only a non-final "na" counts.
fn is_negated(clean: &str) -> bool {
    let words: Vec<&str> = clean.split_whitespace().collect();
    words.iter().enumerate().any(|(i, w)| {
        matches!(*w, "mat" | "kabhi" | "nahi" | "nahin" | "nhi" | "मत" | "कभी" | "नहीं" | "नही" | "नहि")
            || (matches!(*w, "na" | "ना") && i + 1 < words.len())
    })
}

/// Reported speech is somebody else's words, not an instruction to us:
/// "usne kaha youtube kholo", "mummy boli tab band karo", "he said …".
fn is_reported(clean: &str) -> bool {
    clean.split_whitespace().any(|w| {
        matches!(
            w,
            "kaha" | "kahaa" | "bola" | "boli" | "bole" | "kehta" | "kehti" | "kehte"
                | "bataya" | "batayi" | "said" | "told" | "कहा" | "बोला" | "बोली" | "बोले"
                | "कहता" | "कहती" | "कहते" | "बताया"
        )
    })
}

fn is_negated_or_reported(clean: &str) -> bool {
    is_negated(clean) || is_reported(clean)
}

/// The English command for a complete Hindi/Hinglish one: "Arre, youtube kholo na." ->
/// "open youtube", "tab band karo" -> "close tab". `None` for anything else, including
/// plain English and longer sentences the model should read in the user's own words.
pub fn command(raw: &str) -> Option<String> {
    let clean = normalize(raw);
    if clean.is_empty() {
        return None;
    }
    if let Some(english) = exact_phrase(&clean) {
        return Some(english);
    }
    // A negated or reported command is not a command: never strip the
    // negation and run the verb ("youtube mat kholo" must not open YouTube).
    // The model reads the original words instead.
    if is_negated_or_reported(&clean) {
        return None;
    }
    let text = without_fillers(&clean);
    verb_patterns(&text).or_else(|| {
        // Softened / want-frame forms are grammar around the same
        // verb-final command: "zara youtube kholo", "youtube kholo
        // zara", "mujhe youtube kholna hai". Stripping applies only
        // to the verb patterns, never to exact phrases — "zara ruko"
        // is a hold (matched above), and stripping it to "ruko"
        // would turn it into a stop.
        let stripped = strip_softeners(&text);
        (stripped != text).then(|| verb_patterns(&stripped)).flatten()
    })
}

fn verb_patterns(text: &str) -> Option<String> {
    verb_final(text, OPEN_ENDINGS, "open")
        .or_else(|| verb_final(text, CLOSE_ENDINGS, "close"))
        .or_else(|| verb_final(text, SWITCH_ENDINGS, "switch to"))
        .or_else(|| verb_first(text, OPEN_PREFIXES, "open"))
        .or_else(|| verb_first(text, CLOSE_PREFIXES, "close"))
}

/// Leading "zara/thoda/mujhe" and trailing "zara/thoda": politeness and
/// the want-frame, never part of the target name.
fn strip_softeners(text: &str) -> String {
    let mut words: Vec<&str> = text.split_whitespace().collect();
    while words.len() > 1
        && matches!(
            words[0],
            "zara" | "jara" | "thoda" | "thora" | "mujhe" | "ज़रा" | "जरा" | "थोड़ा" | "मुझे"
        )
    {
        words.remove(0);
    }
    while words.len() > 1
        && matches!(
            *words.last().unwrap(),
            "zara" | "jara" | "thoda" | "thora" | "ज़रा" | "जरा" | "थोड़ा"
        )
    {
        words.pop();
    }
    words.join(" ")
}

/// Translate only the opening of a longer sentence: "nahi, chrome kholo" -> "no open chrome",
/// "uske baad whatsapp kholo" -> "and then open whatsapp". The payload is translated too when
/// it is itself a complete verb-final command; otherwise it is kept as spoken.
pub fn lead(raw: &str) -> Option<String> {
    let clean = without_fillers(&normalize(raw));
    if is_reported(&clean) {
        return None;
    }
    // Vocatives after the opening ("nahi yaar dusra wala kholo")
    // or a repeated opening word ("nahi nahi dusra wala kholo") are
    // the same correction; retry with that run dropped. Only words
    // repeating the opening or vocatives are ever dropped, so
    // payload words are never eaten. The longest lead wins: plain
    // "nahi" must not shadow
    // "nahi dusra wala" once the vocative is gone.
    let words: Vec<&str> = clean.split_whitespace().collect();
    // Drop the whole run of repeats/vocatives after the opening
    // ("nahi nahi nahi ...", "nahi yaar yaar ..."), keeping at
    // least one payload word: dropping only the second word left
    // a negated payload and the correction vanished.
    let mut drop_end = 1;
    while drop_end + 1 < words.len()
        && (words[drop_end] == words[0]
            || matches!(
                words[drop_end],
                "yaar" | "bhai" | "arre" | "arey" | "यार" | "भाई" | "अरे"
            ))
    {
        drop_end += 1;
    }
    let variant = if drop_end > 1 {
        Some(
            std::iter::once(words[0])
                .chain(words[drop_end..].iter().copied())
                .collect::<Vec<_>>()
                .join(" "),
        )
    } else {
        None
    };
    let plain = lead_inner(&clean);
    let varied = variant.as_deref().and_then(lead_inner);
    match (plain, varied) {
        (Some((a_len, a)), Some((b_len, b))) => Some(if b_len > a_len { b } else { a }),
        (Some((_, a)), None) => Some(a),
        (None, Some((_, b))) => Some(b),
        (None, None) => None,
    }
}

fn lead_inner(clean: &str) -> Option<(usize, String)> {
    for (hindi, english) in LEADS {
        if let Some(rest) = clean.strip_prefix(hindi) {
            let rest = rest.trim_start();
            if rest.is_empty() || rest.len() == clean.len() {
                continue;
            }
            // The opening must end on a word boundary ("phir" inside another word is not a lead).
            if !clean[hindi.len()..].starts_with(' ') {
                continue;
            }
            // The opening may itself be the negation ("nahi, chrome kholo"
            // is a correction), but a negated payload ("nahi, youtube mat
            // kholo", "phir tab band na karo") is not an instruction at all.
            if is_negated_or_reported(rest) {
                return None;
            }
            return Some((
                hindi.len(),
                match command(rest) {
                    Some(payload) => format!("{english} {payload}"),
                    None => format!("{english} {rest}"),
                },
            ));
        }
    }
    None
}

/// The command, or failing that the sentence with a translated opening.
pub fn interpret(raw: &str) -> Option<String> {
    // A complete phrase wins over a lead reading of it: "ek minute ruko"
    // is a hold, not the lead "ek minute" plus the payload "ruko" (stop).
    if let Some(english) = exact_phrase(&normalize(raw)) {
        return Some(english);
    }
    // A lead opening wins over a verb-final reading of the whole sentence:
    // "uske baad whatsapp kholo" is a dependency, not an app named that.
    lead(raw).or_else(|| command(raw))
}

/// Words that carry no request of their own.
pub fn is_filler(word: &str) -> bool {
    let word = normalize(word);
    FILLERS.contains(&word.as_str()) || WEAK_WORDS.contains(&word.as_str())
}

/// Verbs that need an object before there is anything to do.
pub fn is_bare_verb(word: &str) -> bool {
    BARE_VERBS.contains(&normalize(word).as_str())
}

/// The speaker paused before naming the object, or mid-clause on a postposition.
/// Verb-final Hindi means the object comes first, so this is mostly filler + bare verb
/// ("zara kholo") and dangling endings ("chrome par", "youtube kholo aur").
pub fn is_unfinished(text: &str) -> bool {
    if command(text).is_some() {
        return false;
    }
    let clean = normalize(text);
    let words: Vec<&str> = clean.split_whitespace().collect();
    let Some(last) = words.last() else { return false };
    if DANGLING.contains(last) {
        // Only Hindi grammar dangles; an English clause ending in "me"/"the" is not ours.
        // "ka/ki/ke/mein" are Hindi markers themselves ("youtube ka…"); the
        // English-looking "me" is not, so "show me" stays finished.
        return has_devanagari(&clean)
            || words.iter().any(|w| {
                is_bare_verb(w)
                    || matches!(
                        *w,
                        "nahi" | "nahin" | "aur" | "par" | "pe" | "ko" | "ka" | "ki" | "ke"
                            | "mein"
                    )
            });
    }
    // "<target> band" is mid-phrase: the "karo" is still coming. But
    // "band" is also an English noun ("the band", "rock band"), so only
    // a Hindi context — Devanagari, a Hindi marker, or a known target
    // as the head ("tab band", "chrome band") — waits for the verb.
    if matches!(*last, "band" | "बंद" | "बन्द") && words.len() > 1 {
        let head = &words[..words.len() - 1];
        return has_devanagari(&clean)
            || head.iter().any(|w| {
                matches!(
                    *w,
                    "awaaz" | "awaz" | "ye" | "yeh" | "is" | "us" | "mera" | "meri" | "ko"
                        | "wala" | "wali"
                )
            })
            || lookup(TARGETS, &head.join(" ")).is_some();
    }
    is_bare_verb(last)
        && words[..words.len() - 1]
            .iter()
            .all(|w| is_filler(w) || matches!(*w, "nahi" | "nahin" | "नहीं" | "नही" | "नहि"))
}

/// "settings kholo" may continue with a qualifier. Wait for the end of the phrase.
pub fn may_continue(raw: &str) -> bool {
    command(raw).is_some_and(|c| {
        ["settings", "documents", "downloads", "desktop"]
            .iter()
            .any(|t| c.ends_with(t))
    })
}

const REFUSALS: &[&str] = &[
    "nahi", "nahin", "nhi", "na", "mat", "ruko", "cancel", "नहीं", "नही", "नहि", "ना", "मत", "रुको",
];
/// Complete approval phrases only. Fragments are ambiguous on their own —
/// "hai" (is), "kar" (do…), "do" (give / two), "theek" (fine, maybe),
/// "sahi" (right, maybe), "ha" — and a consent gate must never approve on
/// half a sentence the recognizer happened to catch.
const APPROVALS: &[&str] = &[
    "haan", "han", "bilkul", "theek hai", "thik hai", "sahi hai", "chalega", "kar do",
    "haan kar do", "han kar do", "haan bilkul", "bilkul kar do", "haan theek hai",
    "theek hai kar do", "ok", "okay", "haan haan",
    // Trailing "na" is the urging particle, not a refusal: "kar do na".
    // (Not after "bilkul": an elliptical "bilkul na" still refuses.)
    "kar do na", "theek hai na", "thik hai na", "haan kar do na", "sahi hai na",
    "chalega na", "ok na", "okay na",
    // Code-switched / polite consent: a complete approval frame, never
    // a fragment ("yes" alone stays with the English matcher).
    "ok kar do", "okay kar do", "yes kar do", "haan chalega", "bilkul chalega",
    "sahi hai kar do", "chalega kar do", "zaroor", "zaroor kar do", "kar dijiye",
    "haan kar dijiye", "kijiye", "haan kijiye", "theek hai kijiye", "kar dijie",
    "haan kar dijie", "kijie",
    "हां", "हां", "बिल्कुल", "ठीक है", "सही है", "चलेगा", "कर दो", "हां कर दो",
    "हां बिल्कुल", "ठीक है कर दो", "हां हां",
    "कर दो ना", "ठीक है ना", "हां कर दो ना",
    "ज़रूर", "ज़रूर कर दो", "कर दीजिए", "हां कर दीजिए", "कीजिए", "हां कीजिए",
    "ठीक है कीजिए", "हां चलेगा", "बिल्कुल चलेगा", "सही है कर दो", "चलेगा कर दो",
];

/// The answer to a yes or no question. One refusal is enough ("bilkul nahi", "mat karo"),
/// but an approval must contain nothing else, because "haan" also opens ordinary sentences.
/// Plain English "yes"/"no" stay with the English matcher (`None` here).
pub fn answer(raw: &str) -> Option<bool> {
    // Conversational fillers around a complete answer do not change it
    // ("arre haan", "haan bhai"), but a trailing "na" is kept: it is part
    // of the approval forms above and a refusal on its own.
    let normalized = normalize(raw);
    // "please" is politeness wherever it sits ("ok please kar do",
    // "please mat karo") and never changes polarity; reported forms
    // keep their reporting words, so they still cannot consent.
    let mut words: Vec<&str> = normalized
        .split_whitespace()
        .filter(|w| !matches!(*w, "please" | "प्लीज़"))
        .collect();
    // Strip from both ends until stable, trailing first: "haan" is a
    // leading filler before a command but the answer itself in
    // "haan bhai", so it must not be eaten before "bhai" is gone.
    loop {
        let before = words.len();
        while words.len() > 1
            && matches!(*words.last().unwrap(), "please" | "bhai" | "yaar" | "abhi" | "प्लीज़" | "भाई" | "यार" | "अभी")
        {
            words.pop();
        }
        while words.len() > 1 && LEADING_FILLERS.contains(&words[0]) {
            words.remove(0);
        }
        if words.len() == before {
            break;
        }
    }
    if words.is_empty() {
        return None;
    }
    let clean = words.join(" ");
    // Exact approvals first: several end in the urging "na", which the
    // refusal scan below would otherwise read as a "no".
    if APPROVALS.contains(&clean.as_str()) {
        return Some(true);
    }
    // Reported approval is not consent and must stay None, even in the
    // trailing-"na" urging form ("usne kaha kar do na"), whose final
    // "na" the refusal scan below would otherwise read as a denial.
    // A reported explicit refusal still denies ("usne kaha mat karo").
    if is_reported(&clean) {
        let core = words
            .last()
            .filter(|w| matches!(**w, "na" | "ना"))
            .map(|_| &words[..words.len() - 1])
            .unwrap_or(&words[..]);
        let reported_approval = APPROVALS.iter().any(|approval| {
            let approval: Vec<&str> = approval.split_whitespace().collect();
            core.len() > approval.len()
                && core[core.len() - approval.len()..] == approval[..]
        });
        // A "na" inside the reported approval ("kar do na kar do na")
        // is its urging particle, not a denial; other refusals deny.
        if reported_approval
            && !core
                .iter()
                .any(|w| REFUSALS.contains(w) && !matches!(*w, "na" | "ना"))
        {
            return None;
        }
    }
    // A repeated complete approval is still consent ("kar do na kar
    // do na": the inner "na" is the urging particle of the first unit,
    // not a refusal). Reported forms already returned None above.
    if let Some(unit) = repeated_unit(&words) {
        if APPROVALS.contains(&unit.join(" ").as_str()) {
            return Some(true);
        }
    }
    if words.iter().any(|w| REFUSALS.contains(w)) {
        return Some(false);
    }
    // Somebody else's "haan" is not consent: "usne kaha haan kar do".
    if is_reported(&clean) {
        return None;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_hold_and_cancel_phrases_map_to_english() {
        for (hi, en) in [
            ("Ruko.", "stop"),
            ("Ruk jao!", "stop"),
            ("Arre ruko na", "stop"),
            ("Band karo.", "stop"),
            ("Band kar do abhi", "stop"),
            ("Bas karo", "stop"),
            ("रुको।", "stop"),
            ("बंद करो", "stop"),
            ("Sab band karo", "stop everything"),
            ("सब बंद करो", "stop everything"),
            ("Cancel karo", "cancel"),
            ("Ek minute", "wait"),
            ("Zara ruko", "wait"),
            ("Thoda ruko", "wait"),
            ("एक मिनट", "wait"),
            ("ज़रा रुको", "wait"),
            ("Chhod do", "scratch that"),
            ("Rehne do", "never mind"),
            ("रहने दो", "never mind"),
            ("Pichla kaam band karo", "cancel previous task"),
            ("Haan", "yes"),
            ("Nahi", "no"),
            ("बिल्कुल नहीं", "no"),
            ("Theek hai", "okay"),
        ] {
            assert_eq!(command(hi).as_deref(), Some(en), "{hi}");
        }
    }

    #[test]
    fn verb_final_commands_put_the_target_first() {
        for (hi, en) in [
            ("YouTube kholo", "open youtube"),
            ("Arre, youtube kholo na!", "open youtube"),
            ("Chrome khol do", "open chrome"),
            ("Calculator kholo", "open calculator"),
            ("Settings kholo", "open settings"),
            ("यूट्यूब खोलो", "open youtube"),
            ("youtube खोलो", "open youtube"),
            ("कैलकुलेटर खोलो", "open calculator"),
            ("Visual Studio Code kholo", "open visual studio code"),
            ("Tab band karo", "close tab"),
            ("टैब बंद करो", "close tab"),
            ("Chrome band karo", "close chrome"),
            ("Neeche scroll karo", "scroll down"),
            ("नीचे स्क्रॉल करो", "scroll down"),
            ("Upar scroll karo", "scroll up"),
            ("Thoda neeche scroll karo", "scroll down a bit"),
            ("Sabse neeche scroll karo", "scroll to the bottom"),
            ("Chrome par jao", "switch to chrome"),
            ("Whatsapp pe jao", "switch to whatsapp"),
            ("Naya tab kholo", "new tab"),
            ("Pause karo", "pause it"),
            ("Awaaz band karo", "mute"),
        ] {
            assert_eq!(command(hi).as_deref(), Some(en), "{hi}");
        }
    }

    #[test]
    fn correction_and_dependency_openings_keep_their_payload() {
        for (hi, en) in [
            ("Nahi, chrome kholo", "no open chrome"),
            ("Nahi dusra wala kholo", "no, the other one kholo"),
            ("नहीं, दूसरा वाला खोलो", "no, the other one खोलो"),
            ("Mera matlab tha youtube kholo", "i meant open youtube"),
            ("Ek minute, chrome kholo", "wait open chrome"),
            ("Uske baad whatsapp kholo", "and then open whatsapp"),
            ("Phir neeche scroll karo", "then scroll down"),
            ("Chhod do, chrome kholo", "scratch that open chrome"),
            ("Rehne do, youtube kholo", "never mind open youtube"),
        ] {
            assert_eq!(interpret(hi).as_deref(), Some(en), "{hi}");
        }
    }

    #[test]
    fn english_and_longer_sentences_are_left_alone() {
        for text in [
            "",
            "stop",
            "open youtube",
            "close tab",
            "scroll down",
            "band practice tomorrow",
            "the band karo", // "the" is not a target name
            "don't stop",
            "youtube kholo aur mrbeast search karo",
            "mujhe ek video dikhao jisme gaana ho",
            "yeh wala gaana band karo", // object is a description, not a name
            "kya haal hai",
            "phir milte hain kal",
        ] {
            // "phir milte hain kal" has a lead; it is not a command.
            if text.starts_with("phir") {
                assert_eq!(command(text), None, "{text}");
            } else {
                assert_eq!(interpret(text), None, "{text}");
            }
        }
    }

    #[test]
    fn a_refusal_wins_and_an_approval_must_stand_alone() {
        for text in ["Nahi", "Bilkul nahi", "Mat karo", "Haan nahi", "नहीं", "मत करो", "Ruko"] {
            assert_eq!(answer(text), Some(false), "{text}");
        }
        for text in ["Haan", "Haan, kar do", "Theek hai", "Bilkul", "हां", "ठीक है"] {
            assert_eq!(answer(text), Some(true), "{text}");
        }
        for text in ["", "Haan, youtube kholo", "Yes", "No", "Kya"] {
            assert_eq!(answer(text), None, "{text}");
        }
        // Consent fragments are ambiguous alone and never approve.
        for text in ["Hai", "Kar", "Do", "Theek", "Sahi", "Ha", "है", "कर", "दो", "ठीक", "Kar kar", "Hai hai"] {
            assert_eq!(answer(text), None, "{text}");
        }
        for text in ["Kar do", "Sahi hai", "Chalega", "कर दो", "सही है"] {
            assert_eq!(answer(text), Some(true), "{text}");
        }
        // Reported consent is not consent; a reported refusal still denies.
        assert_eq!(answer("Usne kaha haan kar do"), None);
        assert_eq!(answer("Mummy boli theek hai"), None);
        assert_eq!(answer("Usne kaha mat karo"), Some(false));
    }


    #[test]
    fn negated_and_reported_commands_are_never_run() {
        for text in [
            "YouTube mat kholo",
            "Tab band mat karo",
            "Tab band na karo",
            "Na kholo",
            "Kabhi tab band karo",
            "Kabhi mat kholo",
            "YouTube nahi kholo",
            "Band nahi karo",
            "यूट्यूब मत खोलो",
            "टैब बंद ना करो",
            "कभी टैब बंद करो",
            // Reported speech: somebody else's instruction, not ours.
            "Usne kaha youtube kholo",
            "Mummy boli tab band karo",
            "Woh bola chrome kholo",
            "उसने कहा यूट्यूब खोलो",
            "He said youtube kholo",
            // Negated payload after a correction/dependency opening.
            "Nahi, youtube mat kholo",
            "Phir tab band na karo",
            "Uske baad kabhi chrome kholo",
        ] {
            assert_eq!(interpret(text), None, "{text}");
            assert_eq!(command(text), None, "{text}");
        }
        // The trailing urging particle and the plain refusal still work.
        assert_eq!(command("YouTube kholo na").as_deref(), Some("open youtube"));
        assert_eq!(command("Tab band karo na").as_deref(), Some("close tab"));
        assert_eq!(command("Kabhi nahi").as_deref(), Some("no"));
        assert_eq!(interpret("Nahi, chrome kholo").as_deref(), Some("no open chrome"));
    }

    #[test]
    fn verb_final_ending_needs_a_word_boundary() {
        for text in ["youtubekholo", "tabband karo", "chromepar jao", "youtube khol", "यूट्यूबखोलो"] {
            // "youtube khol" has the boundary and is a real command; the
            // glued forms are single unknown words.
            if text == "youtube khol" {
                assert_eq!(command(text).as_deref(), Some("open youtube"));
            } else {
                assert_eq!(command(text), None, "{text}");
            }
        }
    }

    #[test]
    fn filler_bare_verbs_and_unfinished_clauses() {
        assert!(is_filler("arre") && is_filler("matlab") && is_filler("है") && !is_filler("youtube"));
        assert!(is_bare_verb("kholo") && is_bare_verb("खोलो") && !is_bare_verb("ruko"));
        assert!(is_unfinished("zara kholo") && is_unfinished("chrome par") && is_unfinished("youtube kholo aur"));
        assert!(!is_unfinished("youtube kholo") && !is_unfinished("open the"));
        assert!(may_continue("settings kholo") && !may_continue("youtube kholo"));
    }

    #[test]
    fn exact_phrase_beats_lead_and_urgent_repetition_still_counts() {
        // A complete hold/scratch phrase is not a lead plus a payload:
        // "ek minute ruko" must not become "wait stop".
        for (hi, en) in [
            ("Ek minute ruko", "wait"),
            ("Ek second ruko", "wait"),
            ("Chhod do use", "scratch that"),
            ("Nahi dusra wala", "no, the other one"),
            ("Dusra wala", "the other one"),
            // Urgent repetition is one command said twice, not a new sentence.
            ("Ruko ruko", "stop"),
            ("Band karo band karo", "stop"),
            ("Bas bas", "stop"),
            ("Haan haan", "yes"),
            ("Nahi nahi", "no"),
            ("Theek hai theek hai", "okay"),
            ("Tab band karo tab band karo", "close tab"),
            ("YouTube kholo youtube kholo", "open youtube"),
        ] {
            assert_eq!(interpret(hi).as_deref(), Some(en), "{hi}");
        }
        // A repeated negated command is still negated.
        assert_eq!(interpret("YouTube mat kholo youtube mat kholo"), None);
        // English laughter is not an affirmation: bare "ha" is an
        // ambiguous fragment, never a yes.
        assert_eq!(interpret("Ha ha"), None);
        assert_eq!(interpret("Ha ha ha"), None);
        assert_eq!(command("Ha"), None);
    }

    #[test]
    fn trailing_na_and_fillers_do_not_turn_consent_into_refusal() {
        // Final "na" is the urging particle ("kar do na" = do it, please),
        // the same reading command() already gives "youtube kholo na".
        for text in [
            "Kar do na", "Theek hai na", "Haan kar do na", "कर दो ना", "ठीक है ना",
            "Arre haan", "Haan bhai", "Achha theek hai", "Haan haan",
        ] {
            assert_eq!(answer(text), Some(true), "{text}");
        }
        // Standalone / pre-verbal "na" and an elliptical "bilkul na" still refuse.
        for text in ["Na", "Na karo", "Bilkul na", "Haan nahi", "Arre nahi"] {
            assert_eq!(answer(text), Some(false), "{text}");
        }
        // Reported approval stays None in every form, including the
        // trailing-"na" urging form; a reported refusal still denies.
        for text in [
            "Usne kaha haan kar do", "Usne kaha kar do na", "Mummy boli theek hai na",
            "Woh bola haan kar do na", "उसने कहा कर दो ना",
        ] {
            assert_eq!(answer(text), None, "{text}");
        }
        assert_eq!(answer("Usne kaha mat karo"), Some(false));
    }

    #[test]
    fn ko_demonstratives_verb_first_and_short_forms_are_understood() {
        for (hi, en) in [
            ("Tab ko band karo", "close tab"),
            ("YouTube ko kholo", "open youtube"),
            ("Chrome ko khol do", "open chrome"),
            ("Visual Studio Code ko kholo", "open visual studio code"),
            ("Ye wala tab band karo", "close tab"),
            ("Is window ko band karo", "close window"),
            ("Mera chrome kholo", "open chrome"),
            ("टैब को बंद करो", "close tab"),
            ("यूट्यूब को खोलो", "open youtube"),
            // Hinglish verb-first code-switching.
            ("Kholo youtube", "open youtube"),
            ("Open karo youtube", "open youtube"),
            ("Band karo tab", "close tab"),
            ("Close karo tab", "close tab"),
            // Short / infinitive verb forms ASR actually returns.
            ("Tab band kar", "close tab"),
            ("Tab bandh kar do", "close tab"),
            ("Band kar", "stop"),
            ("Bandh kar do", "stop"),
            ("YouTube kholna hai", "open youtube"),
            ("Tab band karna hai", "close tab"),
            // English direction + karo, and direction + le jao.
            ("Scroll down karo", "scroll down"),
            ("Scroll up kar do", "scroll up"),
            ("Neeche le jao", "scroll down"),
            ("Upar le jao", "scroll up"),
            ("Aur neeche scroll karo", "scroll down"),
            ("Thoda aur upar scroll karo", "scroll up a bit"),
            ("Theek hai, youtube kholo", "okay open youtube"),
            ("Haan youtube kholo", "open youtube"),
        ] {
            assert_eq!(interpret(hi).as_deref(), Some(en), "{hi}");
        }
        // Direction / reference words are not app names to open or switch to.
        for text in ["Wapas kholo", "Dusra kholo", "Upar kholo", "Neeche band karo", "Mat kholo youtube"] {
            assert_eq!(interpret(text), None, "{text}");
        }
    }

    #[test]
    fn unfinished_hindi_clauses_wait_for_the_rest() {
        for text in ["youtube ka", "settings ki", "chrome mein", "tab band", "awaaz band"] {
            assert!(is_unfinished(text), "{text}");
        }
        for text in ["show me", "open the", "youtube kholo", "tab band karo"] {
            assert!(!is_unfinished(text), "{text}");
        }
        // "band" the English noun does not wait for a Hindi verb.
        for text in ["the band", "rock band", "open the band"] {
            assert!(!is_unfinished(text), "{text}");
        }
        assert!(is_unfinished("chrome band") && is_unfinished("ye tab band"));
    }

    #[test]
    fn urgent_repetition_counts_at_any_count() {
        // Shouting a stop four-plus times is still one stop; the old
        // 2-or-3-repeats check read "ruko ruko ruko ruko" as nothing.
        for (hi, en) in [
            ("Ruko ruko ruko ruko", "stop"),
            ("Bas bas bas bas bas", "stop"),
            ("Haan haan haan haan", "yes"),
            ("Nahi nahi nahi nahi", "no"),
            ("Tab band karo tab band karo tab band karo tab band karo", "close tab"),
            ("YouTube kholo youtube kholo youtube kholo youtube kholo", "open youtube"),
        ] {
            assert_eq!(interpret(hi).as_deref(), Some(en), "{hi}");
        }
        // Repeated approval is consent; reported repeated approval is not.
        for text in ["Kar do kar do", "Theek hai theek hai", "Kar do na kar do na"] {
            assert_eq!(answer(text), Some(true), "{text}");
        }
        assert_eq!(answer("Usne kaha kar do kar do"), None);
        assert_eq!(answer("Usne kaha kar do na kar do na"), None);
    }

    #[test]
    fn polite_code_switched_and_softened_forms_are_understood() {
        for (hi, en) in [
            // Polite imperatives (dijiye/kijiye/-iye), Roman + Devanagari.
            ("YouTube khol dijiye", "open youtube"),
            ("YouTube kholiye", "open youtube"),
            ("Tab band kar dijiye", "close tab"),
            ("Tab band kijiye", "close tab"),
            ("Chrome par switch kar do", "switch to chrome"),
            ("Chrome pe le chalo", "switch to chrome"),
            ("यूट्यूब खोल दीजिए", "open youtube"),
            ("टैब बंद कर दीजिए", "close tab"),
            // Softened with zara/thoda around a real command (not "ruko",
            // where zara makes it a hold, checked below).
            ("Zara youtube kholo", "open youtube"),
            ("Thoda youtube kholo", "open youtube"),
            ("YouTube kholo zara", "open youtube"),
            // "mujhe X kholna/band karna hai": the want-frame is grammar,
            // the target is still just X.
            ("Mujhe youtube kholna hai", "open youtube"),
            ("Mujhe tab band karna hai", "close tab"),
            ("मुझे यूट्यूब खोलना है", "open youtube"),
            // Code-switched wait/stop/scroll the owner actually says.
            ("Wait karo", "wait"),
            ("Thoda wait karo", "wait"),
            ("Ek minute wait karo", "wait"),
            ("Stop kar do", "stop"),
            ("Ruko zara", "wait"),
            ("Zara rukna", "wait"),
            ("Upar scroll kar do", "scroll up"),
            ("Neeche scroll karna hai", "scroll down"),
            // Correction lead with a vocative / doubled negation.
            ("Nahi yaar dusra wala kholo", "no, the other one kholo"),
            ("Nahi nahi dusra wala kholo", "no, the other one kholo"),
            ("Wait karo, chrome kholo", "wait open chrome"),
        ] {
            assert_eq!(interpret(hi).as_deref(), Some(en), "{hi}");
        }
        // Zara still softens a stop into a hold, never the reverse.
        assert_eq!(interpret("Zara ruko").as_deref(), Some("wait"));
        assert_eq!(interpret("Arre zara ruko").as_deref(), Some("wait"));
    }

    #[test]
    fn mixed_script_and_format_controls_do_not_break_matching() {
        // ZWNJ/ZWJ inside a word, emoji around it, bidi marks.
        assert_eq!(command("रु\u{200c}को").as_deref(), Some("stop"));
        assert_eq!(command("\u{1f64f} youtube खोलो").as_deref(), Some("open youtube"));
        assert_eq!(command("\u{202a}tab बंद करो\u{202c}").as_deref(), Some("close tab"));
        // Precomposed nukta (ज़ U+095B) vs table form (ज + U+093C).
        assert_eq!(command("\u{095b}रा रुको").as_deref(), Some("wait"));
        // Chandrabindu vs anusvara spellings of the same answer.
        assert_eq!(answer("हा\u{0901}"), Some(true));
        assert_eq!(answer("हा\u{0902}"), Some(true));
        // Two-part vowel sign: क + े + ा for को.
        assert_eq!(normalize("टैब क\u{0947}\u{093e}"), "टैब को");
        // Combining Latin accent and emoji ZWJ sequence stay one word.
        assert_eq!(normalize("cafe\u{0301}"), "cafe");
        assert_eq!(command("youtube kholo \u{1f468}\u{200d}\u{1f4bb}").as_deref(), Some("open youtube"));
        // The rest of the invisible format class: ZWSP, word joiner and
        // soft hyphen inside a word vanish like ZWJ, never split it.
        assert_eq!(command("रु\u{200b}को").as_deref(), Some("stop"));
        assert_eq!(command("you\u{2060}tube kholo").as_deref(), Some("open youtube"));
        assert_eq!(command("tab ba\u{00ad}nd karo").as_deref(), Some("close tab"));
        // Fullwidth Latin/digits (IME output) fold to ASCII.
        assert_eq!(normalize("ＹｏｕＴｕｂｅ"), "youtube");
        assert_eq!(command("ｙｏｕｔｕｂｅ ｋｈｏｌｏ").as_deref(), Some("open youtube"));
    }

    #[test]
    fn timed_waits_match_in_digits_and_devanagari_numerals() {
        // STT writes the duration as digits as often as "ek": ASCII,
        // Devanagari and fullwidth numerals are the same hold, and any
        // count is a wait, not only one.
        for text in [
            "1 minute ruko", "1 min ruko", "2 second ruko", "5 minute",
            "ruko 1 minute", "१ मिनट रुको", "२ सेकंड रुको", "１ ｍｉｎｕｔｅ ｒｕｋｏ",
            "do minute ruko", "teen second ruko",
        ] {
            assert_eq!(interpret(text).as_deref(), Some("wait"), "{text}");
        }
        // A duration inside a longer sentence stays with the model.
        assert_eq!(interpret("2 minute mein youtube kholo"), None);
        assert_eq!(interpret("5 minute ka video dikhao"), None);
    }

    #[test]
    fn polite_and_code_switched_consent_still_never_comes_from_reported_speech() {
        for text in [
            "Ok kar do", "Okay kar do", "Yes kar do", "Haan chalega",
            "Bilkul chalega", "Sahi hai kar do", "Chalega kar do",
            "Zaroor", "Zaroor kar do", "Kar dijiye", "Haan kar dijiye",
            "Kijiye", "Haan kijiye", "Theek hai kijiye",
            "Haan please kar do", "Please kar do", "Ok please kar do",
            "ज़रूर", "कर दीजिए", "हां कर दीजिए",
        ] {
            assert_eq!(answer(text), Some(true), "{text}");
        }
        // Negation anywhere still refuses, polite frame or not.
        for text in [
            "Ok mat karo", "Zaroor mat karo", "Kar dijiye mat", "Haan nahi karna",
            "Bilkul bhi nahi", "Kabhi bhi nahi", "Nahi chahiye", "Mat karna",
            "Please mat karo", "नहीं चाहिए",
        ] {
            assert_eq!(answer(text), Some(false), "{text}");
        }
        // Reported approval in the new forms is still not consent;
        // a reported refusal still denies.
        for text in [
            "Usne kaha ok kar do", "Mummy boli zaroor kar do",
            "Woh bola haan kar dijiye", "उसने कहा कर दीजिए",
            "Usne kaha please kar do",
        ] {
            assert_eq!(answer(text), None, "{text}");
        }
        assert_eq!(answer("Usne kaha nahi chahiye"), Some(false));
        // Negated polite commands are not commands.
        for text in ["YouTube mat kholiye", "Tab band mat kijiye", "Mujhe youtube nahi kholna hai"] {
            assert_eq!(interpret(text), None, "{text}");
        }
    }

    #[test]
    fn nahi_without_anusvara_and_repeated_correction_leads() {
        // नही/नहि (no anusvara) is how the word is commonly typed and
        // often recognised; it must refuse/negate/lead exactly like
        // नहीं, or a correction reads as a fresh command and a
        // refusal reads as silence.
        assert_eq!(command("नही").as_deref(), Some("no"));
        assert_eq!(answer("नही"), Some(false));
        assert_eq!(answer("नहि"), Some(false));
        assert_eq!(interpret("नही, chrome kholo").as_deref(), Some("no open chrome"));
        assert_eq!(interpret("नही दूसरा वाला खोलो").as_deref(), Some("no, the other one खोलो"));
        assert_eq!(interpret("youtube नही खोलो"), None);
        assert_eq!(interpret("youtube मत खोलो"), None);
        // A correction repeated for emphasis is still one correction:
        // dropping only the second word left a negated payload.
        assert_eq!(
            interpret("Nahi nahi nahi dusra wala kholo").as_deref(),
            Some("no, the other one kholo")
        );
        assert_eq!(
            interpret("Nahi yaar yaar dusra wala kholo").as_deref(),
            Some("no, the other one kholo")
        );
        // ...but a genuinely negated payload after the repeats is
        // still not an instruction.
        assert_eq!(interpret("Nahi nahi youtube mat kholo"), None);
    }

    #[test]
    fn matching_is_far_below_one_audio_frame() {
        let text = "arre mujhe youtube par ek lamba video dikhao jisme gaana ho";
        let start = std::time::Instant::now();
        for _ in 0..1_000 {
            assert!(interpret(std::hint::black_box(text)).is_none());
        }
        let each = start.elapsed() / 1_000;
        assert!(each < std::time::Duration::from_millis(1), "{each:?}");
    }
}
