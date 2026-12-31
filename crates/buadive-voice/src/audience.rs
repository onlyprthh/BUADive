//! Route continuous microphone input before it can steer a task or trigger a local action.
//! While a task is running, both partial and final transcripts need evidence of
//! a request. Unrelated speech must never reach the interruption queue.
fn words(raw: &str) -> String {
    // Keep the Devanagari block whole: vowel signs are not alphanumeric and
    // splitting on them would shred Hindi words ("यूट्यूब" -> fragments).
    // One pass, one allocation: this normalization runs several times per
    // partial across the audience gates.
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        // Format controls carry no word boundary: ZWJ/ZWNJ inside a
        // conjunct ("रु\u{200c}को") must vanish, not split the word
        // in two -- hindi::normalize defines that identity, and
        // shredding here routed the realtime partial as an aside
        // while the final on raw text worked. Fullwidth IME forms
        // and Devanagari digits fold to ASCII the same way.
        if matches!(
            c,
            '\u{00ad}' | '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{fe0e}' | '\u{fe0f}'
                | '\u{feff}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        ) {
            continue;
        }
        let c = match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            '\u{0966}'..='\u{096f}' => {
                char::from_u32('0' as u32 + c as u32 - 0x0966).unwrap_or(c)
            }
            other => other,
        };
        if c.is_alphanumeric()
            || matches!(c, '\'' | '’')
            || (matches!(c, '\u{0900}'..='\u{097F}') && !matches!(c, '\u{0964}' | '\u{0965}'))
        {
            if c == '’' {
                out.push('\'');
            } else {
                out.extend(c.to_lowercase());
            }
        } else if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}


/// Pure backchannel ("hmm", "okay", "theek hai", "हाँ"): acknowledged
/// by a human listener, never an instruction. The core supervisor
/// classifier is the single vocabulary for roman forms; it shreds
/// Devanagari (vowel signs are not alphanumeric there), so the
/// Devanagari acknowledgement tokens are composed here instead of
/// forking the roman tables. "yes"/"no" are answers, never
/// backchannel, in either classifier.
pub(crate) fn backchannel(raw: &str) -> bool {
    if buadive_core::supervisor::is_ignorable_backchannel(raw, false) {
        return true;
    }
    let line = words(raw);
    !line.is_empty()
        && line.split_whitespace().all(|token| {
            matches!(
                token,
                "ji" | "haan" | "han" | "theek" | "thik" | "acha" | "accha" | "achha"
                    | "hai" | "sahi" | "bilkul" | "hmm" | "hm" | "yeah" | "okay" | "ok"
                    | "right" | "sure" | "हाँ" | "हां" | "ठीक" | "है" | "अच्छा" | "हम्म"
                    | "जी" | "बिल्कुल" | "सही"
            )
        })
}

/// Backchannel / dependency lead with no instruction of its own:
/// "hmm, open chrome", "after that open chrome", "while that loads
/// open spotify", "uske baad youtube kholo". Stripping it lets the
/// payload decide; the bare lead alone strips to empty and stays
/// silent, and a report behind it ("yeah, she said open it") still
/// fails every payload check below.
fn strip_lead_run(mut line: &str) -> &str {
    loop {
        let stripped = [
            "while that loads ", "while it loads ", "while that's loading ",
            "while that is loading ", "while it's loading ", "in the meantime ",
            "meanwhile ", "after that ", "before that ", "once that's done ",
            "once that is done ", "once done ", "when that's done ", "when done ",
            "uske baad ", "iske baad ", "tab tak ", "उसके बाद ", "इसके बाद ", "तब तक ",
            "theek hai ", "thik hai ", "sahi hai ", "ठीक है ", "सही है ", "got it ",
            "thank you ", "thanks ",
            "hmm ", "hm ", "yeah ", "yep ", "yup ", "right ", "sure ", "okay ", "ok ",
            "haan ", "han ", "ji ", "acha ", "accha ", "achha ", "हाँ ", "हां ",
            "अच्छा ", "हम्म ", "जी ", "uh ", "um ", "erm ", "ah ", "oh ", "well ",
        ]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix));
        match stripped {
            Some(rest) => line = rest,
            None => return line,
        }
    }
}

/// Bare hold ("wait", "ek minute", "hmm wait"): pauses pending work
/// with the same priority a stop cancels it. Without this the
/// partial gate rejected it and only the final decode acted -- as a
/// cancellation, the opposite of what was said.
pub(crate) fn hold_phrase(raw: &str) -> bool {
    let line = words(raw);
    let line = strip_lead_run(strip_preparatory_lead(&line));
    let line = line.strip_prefix("please ").unwrap_or(line);
    let line = line.strip_suffix(" please").unwrap_or(line);
    matches!(
        line,
        "wait" | "hold on" | "hold up" | "wait a second" | "wait a minute"
            | "wait a moment" | "ek minute" | "ek second" | "zara ruko" | "thoda ruko"
            | "hold karo" | "एक मिनट" | "ज़रा रुको" | "थोड़ा रुको"
    )
}

pub fn addressed(raw: &str) -> bool {
    payload(&words(raw)).is_some()
}

pub fn follow_up(raw: &str) -> bool {
    follow_up_line(&words(raw))
}

fn follow_up_line(line: &str) -> bool {
    if !instruction(line) {
        return false;
    }
    // A vocative before the correction marker ("yaar matlab ...",
    // "भाई मतलब ...") is the same follow-up as the bare marker;
    // checking the raw line only recognised hand-listed pairs.
    let line = strip_vocative_lead(line);
    if [
        "after that ", "before that ", "while that loads ", "while it loads ",
        "in the meantime ", "meanwhile ", "uske baad ", "उसके बाद ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
    {
        return true;
    }
    // "<target> nahi, <replacement>" / "<target> ki jagah ...":
    // the correction marker is mid-line, not a prefix.
    {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() >= 3 && matches!(tokens[1], "nahi" | "nahin" | "नहीं") {
            return true;
        }
        if [" ki jagah ", " ke bajaye ", " की जगह ", " के बजाय "]
            .iter()
            .any(|phrase| line.contains(phrase))
        {
            return true;
        }
    }
    let line = strip_lead_run(line);
    [
        "actually ",
        "i meant ",
        "i mean ",
        "i said ",
        "no ",
        "wait ",
        "rather ",
        "instead ",
        "also ",
        "then ",
        "and ",
        "but ",
        "with ",
        "plus ",
        "except ",
        "one more thing ",
        "make it ",
        "make that ",
        "sorry ",
        "not ",
        "galat ",
        "what i meant ",
        "instead of ",
        "after that ",
        "before that ",
        "while that loads ",
        "while it loads ",
        "in the meantime ",
        "meanwhile ",
        "uske baad ",
        "उसके बाद ",
        // Hindi correction / dependency openings.
        "nahi ",
        "nahin ",
        "ek minute ",
        "zara ruko ",
        "mera matlab ",
        "arre matlab ",
        "arey matlab ",
        "acha matlab ",
        "bhai matlab ",
        "matlab ",
        "अरे मतलब ",
        "मतलब ",
        "uske baad ",
        "dusra wala ",
        "नहीं ",
        "एक मिनट ",
        "change it ",
        "use ",
        "add ",
        "nej ",
        "jeg mente ",
        "jeg sagde ",
        "i stedet ",
        "og ",
        "også ",
        "med ",
        "brug ",
        "tilføj ",
        "gør den ",
        "gør det ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

pub fn can_steer_early(raw: &str, active: bool) -> bool {
    if backchannel(raw) {
        return false;
    }
    if active && hold_phrase(raw) {
        return true;
    }
    let line = words(raw);
    if let Some(request) = payload(&line) {
        return request.split_whitespace().count() >= 2;
    }
    let eligible = if active { instruction(&line) } else { site_clause(&line).is_some() };
    eligible && !side_conversation_line(&line, raw)
}

// Display an intended request even when its destination is incomplete or
// the action must wait for final speech. Never display a bystander's aside.
pub(crate) fn show_partial(raw: &str, active: bool, user_activated: bool) -> bool {
    if backchannel(raw) {
        return false;
    }
    let line = words(raw);
    payload(&line).is_some()
        || ((active || user_activated)
            && instruction(&line)
            && !side_conversation_line(&line, raw))
}

/// Check the final text independently. A rejected partial can otherwise
/// interrupt a task as soon as the recognizer finishes the same sentence.
pub(crate) fn accept_final(raw: &str, active: bool) -> bool {
    let line = words(raw);
    if !active {
        return !side_conversation_line(&line, raw);
    }
    if backchannel(raw) {
        return false;
    }
    if hold_phrase(raw) {
        return true;
    }
    if payload(&line).is_some() || buadive_core::app_command::parse(raw).is_some()
        || buadive_core::to_english(raw).is_some()
    {
        return true;
    }
    !side_conversation_line(&line, raw) && instruction(&line)
}

/// Vocative-only lead ("bhai ...", "अरे ..."): address filler with
/// no correction meaning of its own, unlike "matlab".
fn strip_vocative_lead(mut line: &str) -> &str {
    while let Some(rest) = [
        "arre ", "arey ", "aray ", "bhai ", "yaar ", "dekho ", "suno ",
        "achha ", "accha ", "acha ",
        "अरे ", "भाई ", "यार ", "देखो ", "सुनो ", "अच्छा ",
    ]
    .iter()
    .find_map(|prefix| line.strip_prefix(prefix))
    {
        line = rest;
    }
    line
}

/// Hinglish preparatory lead ("arre matlab youtube kholo" = "I mean,
/// open YouTube"): the payload after it decides. Stripping it cannot
/// turn an aside into an instruction -- "arre sam open youtube" and
/// "arre matlab woh kal aayega" still fail every check below. The
/// vocative run is the same one hindi::command strips before a
/// verb-final payload ("bhai youtube kholo"), in either script, so
/// "bhai open youtube" and "अरे मतलब youtube kholo" decide by the
/// same payload instead of falling out of every gate.
fn strip_preparatory_lead(mut line: &str) -> &str {
    // "mera matlab" is not stripped: hindi::lead already maps it to
    // "i mean", including the bare correction "mera matlab tha".
    loop {
        let stripped = strip_vocative_lead(line);
        if stripped != line {
            line = stripped;
            continue;
        }
        match line.strip_prefix("matlab ").or_else(|| line.strip_prefix("मतलब ")) {
            Some(rest) => line = rest,
            None => return line,
        }
    }
}

fn instruction(mut line: &str) -> bool {
    // A complete Hindi/Hinglish command ("youtube kholo", "tab band karo",
    // "ruko") is an instruction, as is a Hindi correction/hold opening
    // ("nahi dusra wala …", "ek minute …"). A bare dependency lead
    // ("phir milte hain") is not.
    loop {
        let stripped = strip_lead_run(strip_preparatory_lead(line));
        if stripped == line {
            break;
        }
        line = stripped;
    }
    // Explicit correction forms whose payload is a bare target:
    // "sorry, firefox", "not chrome, firefox", "galat, chrome
    // kholo", "chrome nahi, firefox", "chrome ki jagah firefox".
    // A report behind the same opener ("sorry, sam is coming",
    // "not now") carries no such payload and stays out.
    if let Some(rest) = ["sorry ", "galat ", "गलत "]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix))
    {
        let first = rest.split_whitespace().next().unwrap_or("");
        if imperative(rest)
            || buadive_core::hindi::command(rest).is_some()
            || matches!(
                first,
                "use" | "switch" | "make" | "do" | "play" | "add" | "change" | "replace"
                    | "remove" | "delete" | "dusra" | "दूसरा" | "not" | "mera" | "मेरा"
                    | "one" | "two" | "three" | "four" | "five" | "six" | "seven"
                    | "eight" | "nine" | "ten" | "blue" | "red" | "green" | "black"
                    | "white" | "yellow" | "pink" | "purple" | "orange"
            )
            || rest.starts_with("i meant")
            || rest.starts_with("i mean")
            || rest.starts_with("the other")
            || !rest.contains(' ')
            || rest.ends_with(" wala")
            || rest.ends_with(" wali")
            || rest.ends_with(" वाला")
            || rest.ends_with(" वाली")
            || rest.ends_with(" one")
        {
            return true;
        }
    }
    if let Some(rest) = line.strip_prefix("not ") {
        let first = rest.split_whitespace().next().unwrap_or("");
        if !matches!(
            first,
            "" | "now" | "today" | "yet" | "sure" | "really" | "again" | "going"
                | "coming" | "here" | "there"
        ) {
            return true;
        }
    }
    {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        // "<target> nahi, <replacement>": the replacement decides.
        if tokens.len() >= 3
            && matches!(tokens[1], "nahi" | "nahin" | "नहीं")
            && !matches!(
                tokens[0],
                "yeh" | "ye" | "woh" | "wo" | "this" | "that" | "it" | "main" | "mein"
            )
        {
            let rest = tokens[2..].join(" ");
            if !rest.contains(' ')
                || imperative(&rest)
                || buadive_core::hindi::command(&rest).is_some()
                || matches!(tokens[2], "dusra" | "दूसरा")
            {
                return true;
            }
        }
        // "<target> ki jagah / ke bajaye <replacement>".
        for phrase in [" ki jagah ", " ke bajaye ", " की जगह ", " के बजाय "] {
            if let Some((_, rest)) = line.split_once(phrase) {
                if !rest.is_empty()
                    && (imperative(rest)
                        || buadive_core::hindi::command(rest).is_some()
                        || !rest.contains(' '))
                {
                    return true;
                }
            }
        }
    }
    if buadive_core::hindi::command(line).is_some() {
        return true;
    }
    // A site clause with its next clause attached ("youtube kholo aur
    // mrbeast search karo") is an instruction even though the whole
    // sentence is not a complete Hindi command phrase.
    if site_clause(line).is_some() {
        return true;
    }
    if let Some(translated) = buadive_core::hindi::lead(line) {
        if ["no", "wait", "i meant", "i mean", "scratch that", "never mind", "the other one"]
            .iter()
            .any(|prefix| {
                translated == *prefix
                    || translated
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with([' ', ',']))
            })
        {
            return true;
        }
    }
    // A connective only joins clauses. "And he tried..." needs to stay
    // silent, whereas "and then open the browser" has its own instruction.
    while let Some(rest) = [
        "uh ", "um ", "hey ", "ok ", "okay ", "now ", "please ", "just ",
        "and ", "also ", "then ", "but ", "one more thing ", "go ahead and ",
        "can you ", "could you ", "would you ", "will you ", "i want you to ",
        "i need you to ", "i'd like you to ", "i would like you to ",
        "hej ", "og ", "også ", "så ", "men ", "kan du ", "vil du ", "kunne du ",
        "lige ", "venligst ", "jeg vil gerne have dig til at ",
    ].iter().find_map(|prefix| line.strip_prefix(prefix)) {
        line = rest;
    }
    if imperative(line) || matches!(line, "pause" | "resume" | "continue" | "keep going"
        | "go ahead" | "undo" | "redo" | "try again" | "start over" | "skip" | "go back"
        | "faster" | "slower" | "fortsæt" | "fortryd" | "prøv igen" | "start forfra"
        | "hurtigere" | "langsommere" | "gå tilbage" | "vent" | "hold on")
    {
        return true;
    }
    if [
        "start ", "play ", "give it ", "give me ", "include ", "put ", "keep ", "pause ", "resume ", "continue ", "switch back ", "focus ",
        "navigate ", "return to ", "select ", "choose ", "enter ", "write ", "create ",
        "save ", "copy ", "paste ", "delete ", "remove ", "send ", "edit ", "read ",
        "look up ", "tell me ", "help me ", "summarize ", "explain ", "check ", "set ",
        "turn ", "run ", "use ", "add ", "make ", "change ", "replace ", "undo ",
        "skip ", "don't ", "do not ", "why did you ", "what are you doing",
        "åbn ", "åbne ", "luk ", "lukke ", "skift ", "skifte ", "gå til ", "flyt ",
        "flytte ", "tryk ", "trykke ", "klik ", "klikke ", "rul ", "søg ", "søge ",
        "vis ", "vise ", "skriv ", "skrive ", "vælg ", "brug ", "bruge ", "gør ",
        "gøre ", "lav ", "lave ", "tilføj ", "tilføje ", "ændr ", "ændre ", "spil ",
        "afspil ", "sæt ", "slet ", "gem ", "fortsæt ", "hvad laver du",
    ].iter().any(|prefix| line.starts_with(prefix)) {
        return true;
    }

    // An explicitly marked correction or constraint can have a bare noun,
    // number or color as its entire payload. Exclude reports and reactions.
    let Some(rest) = [
        "actually ", "i meant ", "i mean ", "i said ", "no ", "wait ", "rather ",
        "instead ", "with ", "plus ", "except ", "not the ",
        "what i meant was ", "what i meant ", "nej ", "vent ",
        "jeg mente ", "jeg sagde ", "i stedet ", "med ", "uden ", "det skal være ",
    ].iter().find_map(|prefix| line.strip_prefix(prefix)) else {
        return false;
    };
    let rest = ["i meant ", "i said ", "i mean ", "jeg mente ", "jeg sagde "]
        .iter().find_map(|prefix| rest.strip_prefix(prefix)).unwrap_or(rest);
    let first = rest.split_whitespace().next().unwrap_or("");
    !matches!(first, "" | "he" | "she" | "they" | "we" | "i" | "him" | "her" | "them"
        | "it's" | "that's" | "it" | "what" | "why" | "how" | "han" | "hun" | "de"
        | "vi" | "jeg" | "ham" | "hende" | "hvad" | "hvorfor" | "hvordan")
        && !matches!(rest, "the" | "a" | "an" | "uh" | "um" | "den" | "det" | "en" | "et")
        && !["this is ", "that is ", "det er ", "den er "].iter().any(|p| rest.starts_with(p))
}

fn imperative(line: &str) -> bool {
    [
        "open ", "launch ", "switch ", "go to ", "search ", "find ", "show ", "close ", "click ",
        "scroll ", "move ", "resize ", "draw ", "type ", "press ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

/// A clear imperative can stream the first planned action. Ambiguous speech
/// waits for the full audience decision, even during a conversation.
pub fn direct_request(raw: &str) -> bool {
    let line = words(raw);
    if side_conversation_line(&line, raw) {
        return false;
    }
    let line = strip_lead_run(strip_preparatory_lead(&line));
    let line = ["sorry ", "galat ", "गलत "]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix))
        .unwrap_or(line);
    if imperative(line) {
        return true;
    }
    // A site clause whose next clause is a search ("youtube kholo
    // aur mrbeast search karo") is the same clear imperative with a
    // clause attached; without this the idle ack/navigation gate
    // blocked the Hindi form that can_steer_early already allowed.
    if site_clause(line).is_some() {
        return true;
    }
    // Verb-final Hindi imperative: "youtube kholo" / "tab band karo".
    buadive_core::hindi::command(line).is_some_and(|english| imperative(&english))
}

// Two-word, fixed destinations only. In particular, "Open YouTube" alone
// may still become "Open YouTube Music". Never stream the search terms.
fn site_clause(line: &str) -> Option<&str> {
    // The earliest separator in the line, not the first separator type
    // that matches anywhere: "youtube kholo aur … and …" breaks at
    // "aur", and searching for " and" first hid the Hindi clause.
    let (pos, sep_len) = [" and", " then", " aur", " phir", " और", " फिर"]
        .iter()
        .filter_map(|sep| line.find(sep).map(|pos| (pos, sep.len())))
        .min_by_key(|(pos, _)| *pos)?;
    let head = &line[..pos];
    let rest = &line[pos + sep_len..];
    if !matches!(
        head,
        "open youtube" | "launch youtube" | "open github" | "launch github"
            | "youtube kholo" | "github kholo" | "यूट्यूब खोलो" | "गिटहब खोलो"
    ) {
        return None;
    }
    if rest.is_empty() {
        return Some(head);
    }
    let tail = rest.strip_prefix(' ')?;
    let tail = tail
        .strip_prefix("then ")
        .or_else(|| tail.strip_prefix("phir "))
        .or_else(|| tail.strip_prefix("फिर "))
        .unwrap_or(tail);
    // Only the clause immediately after the head decides: a search verb
    // in a later clause ("aur delete karo and search karo") does not
    // make the next clause a search, and the head must not dispatch
    // before that clause is understood.
    let clause_end = [" and ", " then ", " aur ", " phir ", " और ", " फिर "]
        .iter()
        .filter_map(|joiner| tail.find(joiner))
        .min()
        .unwrap_or(tail.len());
    let clause = &tail[..clause_end];
    // Hindi puts the search verb last: "aur mrbeast search karo". The
    // verb must be a whole word, not a suffix ("research karo" is not a
    // search clause).
    let verb_final = ["search karo", "search करो", "khojo", "dhoondho", "खोजो", "ढूंढो", "ढूँढो"].iter().any(|verb| {
        clause == *verb
            || clause
                .strip_suffix(verb)
                .is_some_and(|before| before.ends_with(' '))
    });
    (matches!(
        tail.split_whitespace().next(),
        Some("search" | "find" | "show" | "khojo" | "dhoondho" | "खोजो" | "ढूंढो" | "ढूँढो")
    ) || verb_final)
        .then_some(head)
}

/// Require agreement across distinct recognizer updates and an explicit
/// clause break. Only the first clause may be dispatched before finalization.
pub(crate) fn navigation_head(previous: &str, current: &str, user_activated: bool) -> Option<String> {
    if current.contains(['-', '+']) || previous.contains(['-', '+']) {
        return None; // Never normalize a relative workspace number to an absolute one.
    }
    let line = words(current);
    let before = words(previous);
    if let Some(head) = site_clause(&line) {
        return (user_activated && can_steer_early(current, false) && direct_request(previous) && before != line
            && (before == head || site_clause(&before) == Some(head)))
            .then(|| head.to_string());
    }
    let (head, next) = line.split_once(" and ").or_else(|| line.split_once(" then "))?;
    let next = next.strip_prefix("then ").unwrap_or(next);
    if !imperative(next) || !direct_request(current)
        || !["switch to workspace ", "go to workspace "].iter().any(|p| head.starts_with(p))
    {
        return None;
    }
    let old_tail = before.strip_prefix(head)?;
    if !matches!(old_tail.split_whitespace().next(), None | Some("and" | "then")) {
        return None;
    }
    Some(head.to_string())
}

fn payload(clean: &str) -> Option<&str> {
    let mut rest = clean;
    while let Some(tail) = ["uh ", "um ", "hey ", "ok ", "okay ", "hi ", "hello ", "yo ", "hej "]
        .iter()
        .find_map(|prefix| rest.strip_prefix(prefix))
    {
        rest = tail;
    }
    ["skydive", "sky dive", "bua dive", "buadive", "dive"]
        .iter()
        .find_map(|name| {
            let tail = rest.strip_prefix(name)?;
            if tail.is_empty() {
                Some("")
            } else {
                tail.strip_prefix(' ')
            }
        })
}

pub fn side_conversation(raw: &str) -> bool {
    side_conversation_line(&words(raw), raw)
}

fn side_conversation_line(text: &str, raw: &str) -> bool {
    if payload(text).is_some() {
        return false;
    }
    let mut line = text;
    while let Some(tail) = [
        "uh ",
        "um ",
        "yeah ",
        "well ",
        "so ",
        "like ",
        "and ",
        "but ",
        "then ",
        "actually ",
        "also ",
        "no ",
        "wait ",
        "sorry ",
        "galat ",
        "गलत ",
        "hmm ",
        "yeah ",
        "right ",
        "meanwhile ",
        "okay ",
        "ok ",
        "og ",
        "så ",
        "men ",
        "nej ",
        "også ",
    ]
    .iter()
    .find_map(|prefix| line.strip_prefix(prefix))
    {
        line = tail;
    }
    // A report, quotation, or a request directed at another person can
    // contain a perfectly valid desktop command.
    let starts = |prefix: &str| {
        line == prefix
            || line
                .strip_prefix(prefix)
                .is_some_and(|s| s.starts_with(' '))
    };
    if [
        "i was saying",
        "i told",
        "he said",
        "she said",
        "they said",
        "he told",
        "she told",
        "they told",
        "he",
        "she",
        "they",
        "han",
        "hun",
        "de sagde",
        "jeg fortalte",
        "we were",
        "i'm talking to",
        "i am talking to",
        "are you coming",
        "how was your",
        "how are you doing",
        "what are you doing tonight",
        "see you",
        "i'll call",
        "call you back",
        "nice to meet you",
        "talk to you",
        "pass me",
        "can you pass me",
        "can you hear me on the call",
        "mom",
        "mum",
        "dad",
        "honey",
        "babe",
        "bro",
        "dude",
    ]
    .iter()
    .any(|s| starts(s))
    {
        return true;
    }
    if follow_up_line(text) {
        return false;
    }
    // Do not mistake a noun in dictated text or a search string for an addressee.
    let Some((first, rest)) = line.split_once(' ') else {
        return false;
    };
    let other = if matches!(first, "hey" | "hi" | "hello") {
        rest
    } else if raw.split_once(',').is_some_and(|(s, _)| words(s) == first)
        && !matches!(
            first,
            "okay"
                | "ok"
                | "please"
                | "actually"
                | "now"
                | "wait"
                | "no"
                | "yes"
                | "then"
                | "next"
                | "first"
                | "instead"
                | "sure"
                | "sorry"
                | "galat"
                | "गलत"
                | "hmm"
                | "yeah"
                | "right"
                | "meanwhile"
                | "arre"
                | "arey"
                | "aray"
                | "bhai"
                | "yaar"
                | "dekho"
                | "suno"
                | "achha"
                | "accha"
                | "acha"
                | "अरे"
                | "भाई"
                | "यार"
                | "देखो"
                | "सुनो"
                | "अच्छा"
                | "nej"
                | "vent"
                | "og"
                | "også"
                | "med"
        )
    {
        line
    } else {
        return false;
    };
    let name = other.split_whitespace().next().unwrap_or("");
    !matches!(
        name,
        "can"
            | "could"
            | "would"
            | "will"
            | "please"
            | "what"
            | "how"
            | "why"
            | "where"
            | "when"
            | "who"
            | "is"
            | "do"
            | "show"
            | "open"
            | "go"
            | "find"
            | "play"
            | "switch"
            | "close"
            | "start"
            | "stop"
            | "click"
            | "type"
            | "search"
            | "move"
            | "resize"
            | "launch"
            | "tell"
            | "help"
            | "set"
            | "turn"
            | "write"
            | "read"
            | "explain"
            | "take"
            | "scroll"
            | "kan"
            | "vil"
            | "kunne"
            | "åbn"
            | "skift"
            | "flyt"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hindi_commands_and_corrections_are_instructions() {
        for text in ["YouTube kholo", "Tab band karo", "Neeche scroll karo", "Ruko",
                     "यूट्यूब खोलो", "Nahi dusra wala kholo", "Ek minute chrome kholo"] {
            assert!(instruction(&words(text)), "{text}");
            assert!(accept_final(text, true), "{text}");
        }
        assert!(direct_request("YouTube kholo"));
        assert!(direct_request("Tab band karo"));
        // Preparatory Hinglish lead: payload decides, in both the
        // active-task gate and the idle direct-request gate. The
        // filler alone acked but its payload never steered early.
        assert!(can_steer_early("Arre matlab youtube kholo", true));
        assert!(direct_request("Arre matlab youtube kholo"));
        assert!(follow_up("Arre matlab youtube kholo"));
        assert!(can_steer_early("Mera matlab tha", true));
        // Stripping the lead never promotes an aside or a report.
        assert!(!instruction(&words("Arre matlab woh kal aayega")));
        assert!(!can_steer_early("Arre Sam, open YouTube", true));
        assert!(!direct_request("Arre matlab youtube mat kholo"));
        // Hindi site clauses stream early exactly like English ones.
        assert!(can_steer_early("YouTube kholo aur search karo", false));
        assert_eq!(
            navigation_head("YouTube kholo", "YouTube kholo aur mrbeast search karo", true)
                .as_deref(),
            Some("youtube kholo")
        );
        assert!(!can_steer_early("YouTube kholo aur delete karo", false));
        assert!(navigation_head("YouTube kholo", "YouTube kholo aur delete karo", true).is_none());
        assert!(follow_up("Nahi dusra wala kholo"));
        // Side talk and bare dependency leads stay out.
        assert!(!instruction(&words("Phir milte hain kal")));
        assert!(!direct_request("Band practice kal hai"));
    }

    #[test]
    fn idle_hindi_site_clause_and_preparatory_variants_are_direct() {
        // Idle capture gates ack/navigation on direct_request: the
        // Hindi site clause streamed early in can_steer_early but was
        // not "direct", so it got no ack and no navigation head until
        // final silence -- English "open youtube and search" did.
        assert!(direct_request("YouTube kholo aur"));
        assert!(direct_request("YouTube kholo aur mrbeast search karo"));
        assert!(direct_request("यूट्यूब खोलो और mrbeast search karo"));
        assert!(!direct_request("YouTube kholo aur delete karo"));
        // Preparatory lead variants people actually say: the payload
        // decides, in either script, whatever vocative opens it.
        for text in [
            "Arey matlab youtube kholo",
            "Acha matlab youtube kholo",
            "Bhai matlab youtube kholo",
            "अरे मतलब youtube kholo",
            "मतलब youtube kholo",
            "Bhai open youtube",
        ] {
            assert!(can_steer_early(text, true), "{text}");
            assert!(direct_request(text), "{text}");
        }
        assert!(follow_up("अरे मतलब youtube kholo"));
        // Stripping wider leads never promotes an aside/report/negation.
        for text in [
            "Bhai matlab woh kal aayega",
            "अरे मतलब youtube mat kholo",
            "Bhai Sam, open YouTube",
            "Arey matlab usne kaha youtube kholo",
        ] {
            assert!(!can_steer_early(text, true), "{text}");
            assert!(!direct_request(text), "{text}");
        }
    }

    #[test]
    fn hindi_site_clause_uses_earliest_separator_and_word_boundaries() {
        // A later English clause must not hide the Hindi clause break.
        assert!(can_steer_early(
            "YouTube kholo aur mrbeast search karo and open github",
            false
        ));
        // "research karo" is not a search clause ("search karo" suffix).
        assert!(!can_steer_early("YouTube kholo aur research karo", false));
        assert!(!can_steer_early("YouTube kholo aur delete karo", false));
    }

    #[test]
    fn site_clause_search_must_be_the_next_clause() {
        // A search verb in a later clause does not make the clause right
        // after the head a search: "delete karo" may refer to the current
        // tab, so the head must not dispatch before it is understood.
        assert!(!can_steer_early(
            "YouTube kholo aur delete karo and search karo", false));
        assert!(!can_steer_early(
            "Open YouTube and delete it and search karo", false));
        assert!(can_steer_early(
            "YouTube kholo aur mrbeast search karo and open github", false));
    }

    #[test]
    fn idle_sites_require_distinct_matching_updates_and_a_boundary() {
        let boundary = "Open YouTube and";
        let full = "Open YouTube and search for cats";
        for active in [false, true] {
            assert!(can_steer_early(boundary, active));
            assert!(can_steer_early(full, active));
            assert!(!can_steer_early("I told him to open YouTube", active));
            assert!(!show_partial("Hey Sam, open YouTube", active, true));
        }
        assert_eq!(navigation_head(boundary, full, true).as_deref(), Some("open youtube"));
        assert_eq!(navigation_head("Launch GitHub", "Launch GitHub then find a project", true)
            .as_deref(), Some("launch github"));
        for prev in ["", "Open GitHub", "Open YouTube Music", boundary, "I told him to open YouTube"] {
            assert!(navigation_head(prev, boundary, true).is_none(), "{prev}");
        }
        for text in ["Open YouTube", "Open YouTube Studio and", "Open YouTube and actually no",
            "Open YouTube and then delete a video", "Open Docs and", "Open YouTube and send it",
            "Buy a subscription and", "Open a link and", "Open YouTube or GitHub"]
        {
            assert!(!can_steer_early(text, false), "{text}");
            assert!(navigation_head("Open YouTube", text, true).is_none(), "{text}");
        }
    }

    #[test]
    fn early_navigation_needs_stability_and_a_real_next_clause() {
        let prior = "Go to workspace two.";
        let next = "Go to workspace two and open Firefox";
        assert_eq!(navigation_head(prior, next, false).as_deref(), Some("go to workspace two"));
        assert!(navigation_head("Go to workspace three", next, true).is_none());
        assert!(navigation_head("Go to workspace twenty", next, true).is_none());
        assert!(navigation_head("Go to workspace -2", "Go to workspace -2 and open mail", true).is_none());
        for text in ["Go to workspace two", "Go to workspace two and", "Go to workspace two or four",
            "Go to workspace two and actually no", "I told him to go to workspace two and open mail",
            "Switch to next workspace and open mail", "Move this window to workspace two and open mail"]
        {
            assert!(navigation_head(prior, text, true).is_none(), "{text}");
        }
    }

    #[test]
    fn reactions_and_fragments_do_not_preempt_active_work() {
        for text in [
            "The Orden", "the other thing", "on the", "what the fuck is it doing?",
            "Hvad fanden laver den?", "hvorfor gør den det", "det ser sjovt ud",
            "And he tried to open a terminal", "and he", "and then she asked me",
            "And I think that looks better", "Also, the other guy agreed", "Og hun åbnede den",
            "Actually this is funny", "No, I don't think so", "With him", "and then please",
            "Can you believe it?", "Please pass me the salt", "Can you grab my bag?",
        ] {
            assert!(!can_steer_early(text, true), "partial: {text}");
            assert!(!accept_final(text, true), "final: {text}");
            assert!(!follow_up(text), "follow-up: {text}");
        }
        assert!(accept_final("What is that on the screen?", false));
    }

    #[test]
    fn keep_natural_corrections_commands_and_explicit_addresses() {
        for text in [
            "Okay, I want you to go to workspace two", "Can you please move it to the left?",
            "Actually make it green", "No, I meant three", "And then open a terminal",
            "Also, add a title", "With two rows", "Keep going", "Nej, jeg mente tre",
            "Jeg sagde blå", "Og tilføj en overskrift", "Kan du lige åbne Firefox?",
            "Skift til skrivebord to", "Hej Skydive, hvad sker der?", "Hey Skydive, what's that?",
        ] {
            assert!(can_steer_early(text, true), "partial: {text}");
            assert!(accept_final(text, true), "final: {text}");
        }
        for text in ["Открой браузер", "افتح المتصفح", "Tunggu sebentar", "Hide the notch", "Fortsæt"] {
            assert!(accept_final(text, true), "{text}");
        }
    }

    #[test]
    fn speech_routing() {
        for s in [
            "Hey Sam, open the window",
            "I told him to click send",
            "And I told him to open mail",
            "No, Mom, can you pass me the salt?",
            "Actually, he said close it",
            "Sarah, could you open Firefox?",
            "Yeah, she said close it",
            "Can you pass me the salt?",
            "Dad, look at that",
        ] {
            assert!(side_conversation(s), "{s}");
            assert!(!can_steer_early(s, true), "{s}");
        }
        for s in [
            "Can you open Firefox?",
            "Open a terminal",
            "Hey, what time is it?",
            "Type 'hey Sam, please call'",
            "Hey Skydive",
            "Okay, close it",
            "Switch to workspace three",
            "Hey BUA Dive, help",
            "Search for she said",
            "Go back",
        ] {
            assert!(!side_conversation(s), "{s}");
        }
        for text in [
            "Actually, make it blue",
            "I said red",
            "Also, open mail",
            "and add a header",
            "Also, give it a roof",
            "No, the second one",
            "With, uh, two tabs",
            "Open the first link",
        ] {
            assert!(can_steer_early(text, true), "{text}");
        }
        assert!(!can_steer_early("I told him to open mail", true));
        assert!(direct_request("Draw me a two-story house."));
        assert!(!direct_request("Could you grab my bag?"));
        assert!(!direct_request("I told him to scroll down."));
        assert!(addressed("Uh, hey Sky Dive!"));
        assert!(!addressed("We talked about Skydive"));
        assert!(!can_steer_early("Okay, Skydive. Star.", true));
        assert!(!can_steer_early("Hey Sky Dive, stop", true));
        assert!(!can_steer_early("Open the first link", false));
        assert!(can_steer_early("Hey Skydive, open Firefox", false));
    }

    #[test]
    fn hindi_vocative_comma_and_devanagari_clauses_route_like_roman() {
        // ASR punctuates a vocative with a comma: "Bhai, youtube
        // kholo" is the same address as "Bhai youtube kholo", not
        // speech to another person named Bhai.
        for text in [
            "Bhai, youtube kholo",
            "Arre, tab band karo",
            "Yaar, open youtube",
            "अरे, यूट्यूब खोलो",
            "भाई, यूट्यूब खोलो",
        ] {
            assert!(!side_conversation(text), "{text}");
            assert!(can_steer_early(text, true), "{text}");
        }
        assert!(direct_request("Bhai, youtube kholo"));
        assert!(direct_request("अरे, यूट्यूब खोलो"));
        // A real addressee after the vocative still stays out.
        assert!(!direct_request("Bhai Sam, open YouTube"));
        // Every vocative + matlab is a correction follow-up, in
        // either script, not only the hand-listed few.
        for text in [
            "Yaar matlab youtube kholo",
            "Dekho matlab youtube kholo",
            "भाई मतलब youtube kholo",
            "सुनो मतलब youtube kholo",
        ] {
            assert!(follow_up(text), "{text}");
        }
        assert!(!follow_up("Bhai youtube kholo"), "bare vocative is not a correction");
        // The search must be the clause right after the head in
        // Devanagari too: a delete clause first must not dispatch.
        assert!(!can_steer_early(
            "यूट्यूब खोलो और delete करो और search करो",
            false
        ));
        assert!(can_steer_early(
            "यूट्यूब खोलो और mrbeast search करो और delete करो",
            false
        ));
        assert!(can_steer_early("Open YouTube and phir search cats", false));
    }

    #[test]
    fn format_controls_inside_hindi_words_do_not_shred_realtime_routing() {
        // hindi::normalize drops ZWJ/ZWNJ/ZWSP inside words (ASR and
        // keyboards emit them in conjuncts), but the audience
        // normalizer turned them into word breaks first: the same
        // Hindi command routed as an aside in realtime partials and
        // only worked at final dispatch on the raw text.
        for text in [
            "रु\u{200c}को",
            "यूट्यूब खो\u{200c}लो",
            "नहीं दूसरा वाला खो\u{200d}लो",
            "यूट्यूब खोलो और mrbeast search करो",
        ] {
            assert!(can_steer_early(text, true), "partial: {text:?}");
            assert!(accept_final(text, true), "final: {text:?}");
            assert!(!side_conversation(text), "aside: {text:?}");
        }
        assert!(direct_request("यूट्यूब खो\u{200c}लो"));
        // Fullwidth IME output is the same clause, not a new language.
        assert!(can_steer_early("ｏｐｅｎ ｙｏｕｔｕｂｅ ａｎｄ search cats", false));
    }
    #[test]
    fn backchannel_dependency_and_correction_clauses_route_while_task_runs() {
        // Pure acknowledgement never steers, shows, or finalizes
        // during a task -- including the Hindi forms that used to
        // read as commands. Idle, it remains ordinary chat.
        for text in ["hmm", "okay", "got it", "thank you", "theek hai", "haan",
                     "हाँ", "ठीक है", "acha theek hai", "okay okay"] {
            assert!(backchannel(text), "{text}");
            assert!(!can_steer_early(text, true), "{text}");
            assert!(!accept_final(text, true), "{text}");
            assert!(!show_partial(text, true, true), "{text}");
        }
        assert!(accept_final("thank you", false));
        assert!(!backchannel("yes") && !backchannel("no") && !backchannel("okay stop"));

        // Dependency / parallel clauses and acknowledgement-led
        // clauses carry a real instruction behind the lead; they
        // used to be dropped whole while a task ran.
        for text in ["after that open chrome", "while that loads open spotify",
                     "in the meantime open chrome", "uske baad youtube kholo",
                     "hmm open chrome", "yeah youtube kholo", "got it, open chrome",
                     "theek hai chrome kholo"] {
            assert!(can_steer_early(text, true), "{text}");
            assert!(accept_final(text, true), "{text}");
        }
        assert!(follow_up("after that open chrome"));
        // Bare leads and reports behind them stay silent.
        for text in ["after that", "while that loads", "yeah, she said open it",
                     "hmm, he tried to open a terminal"] {
            assert!(!can_steer_early(text, true), "{text}");
            assert!(!accept_final(text, true), "{text}");
        }

        // Natural corrections reach the running task.
        for text in ["sorry, use chrome", "sorry, firefox", "not chrome, firefox",
                     "galat, chrome kholo", "chrome nahi, firefox",
                     "chrome ki jagah firefox kholo", "what i meant was chrome",
                     "instead of chrome, firefox"] {
            assert!(can_steer_early(text, true), "{text}");
            assert!(accept_final(text, true), "{text}");
            assert!(follow_up(text), "follow-up: {text}");
        }
        for text in ["sorry, sam is coming tomorrow", "not now", "sorry mom, pass the salt"] {
            assert!(!can_steer_early(text, true), "{text}");
            assert!(!accept_final(text, true), "{text}");
        }
        assert!(direct_request("sorry, open chrome"));
        assert!(direct_request("hmm open youtube"));

        // Bare hold steers with hold priority during a task only.
        for text in ["wait", "please wait", "hmm wait", "ek minute", "zara ruko"] {
            assert!(hold_phrase(text), "{text}");
            assert!(can_steer_early(text, true), "{text}");
            assert!(accept_final(text, true), "{text}");
            assert!(!can_steer_early(text, false), "{text}");
        }
    }

}
