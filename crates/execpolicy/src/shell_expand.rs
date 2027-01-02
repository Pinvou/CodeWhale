//! Expand a shell command line into the set of commands a shell would run.
//!
//! Deny rules are the one gate that holds under `AskForApproval::Never`, so
//! they cannot be matched against the raw command string: the string a user
//! types and the set of commands the shell executes are different things. A
//! command substitution runs its body (`` `rm -rf /` ``, `$(rm -rf /)`), a
//! quoted argument executes with the quotes removed (`rm -rf "/"`), and a
//! wrapper hands its payload straight back to a shell (`bash -c '…'`,
//! `eval '…'`, `sudo …`).
//!
//! Matching one string pattern per metacharacter loses that race by
//! construction — every new quoting or wrapping form is another bypass. This
//! module instead tokenizes the command the way a POSIX shell word-splits it
//! and returns *every* command line that would actually be executed, so deny
//! rules can be matched against each one.
//!
//! Deliberately conservative in the deny direction: when a construct is
//! ambiguous the expander emits extra candidate command lines rather than
//! fewer. Over-emitting only makes deny matching stricter — but it is not
//! *inert*: every builtin rule is `* <path>`, so an extra candidate that
//! carries a bare path token is denied on sight. A heredoc body emitted as
//! its own command line denies that way (`cat <<EOF` with `/etc/shadow` in
//! the body mentions the path as data, and bash never execs it as an
//! argument) — that is the documented deny-on-mention posture, not an
//! equivalence claim. Under-emitting is a bypass.
//!
//! What it does *not* do is evaluate anything: `$VAR` is left as literal text,
//! and single-quoted text is never treated as code (`echo '` + "`" + `rm -rf /`" +
//! "`" + `'` really does just print). What it *does* model is where the shell
//! breaks words around substitutions: an unquoted substitution's result
//! undergoes word splitting, so the literals flanking `${…}`/`$(…)`/backtick
//! forms are emitted as separate words instead of gluing into one token. The
//! residual gap needs value evaluation and stays a documented limit: a
//! substitution whose output is a path *fragment* spliced between literals
//! (`cat $(echo /etc)/shadow`) emits the tail fragment alone. Fidelity to
//! shell semantics is the point in both directions.
//!
//! Two approximations close the boundary faces that need no value
//! evaluation. An operator form (`${x:-lit}`, `${x:+lit}`, `${x:=lit}`,
//! `${x:?lit}`, and the bare `-`/`+`/`=`/`?` twins) puts its literal word
//! into argv whenever the operator fires (`${x:+…}` whenever the variable
//! is set — `${HOME:+…}` always does; `${x:?…}` in fact never does, since
//! bash aborts the shell and the word lands on stderr — emitting it is
//! pure over-emission), so the literal contributes to the glued candidate
//! in the unquoted face *and* in the double-quoted face: bash applies
//! quote removal to the operator's word, so `"${x:-"/etc/shadow"}"`,
//! `${x:-$'/etc/shadow'}`, and the subscript/positional twins
//! (`${x[0]:-…}`, `${10:-…}`) all reach the same glued token, and a
//! quoted operator face never splits so the glue lands in the quoted word
//! alone. Every other substitution contributes an empty value to the
//! glued candidate, so a spelling written across an expansion boundary
//! (`/etc/shado${W}w` with `W` unset) is still emitted as the one token
//! bash would execute. A decoded NUL (`$'\0'`, `\x00`, `\u` zero forms,
//! `\c@`) truncates the word the way bash truncates an argv element at its
//! first NUL byte, so the emitted spelling equals the executed argv. And
//! when the depth or command-line budget caps drop part of the expansion,
//! [`expanded_commands_checked`] reports the truncation so deny callers can
//! refuse the command outright: a cap-truncated candidate list cannot be
//! trusted, because under-emitting is a bypass.
//!
//! One second-parse face is followed and two stay disclosed limits. A
//! here-string payload (`bash <<< 'cat /etc/sha""dow'`) reaches a second
//! bash parse that folds splices the outer parse only sees as data, so the
//! payload text is re-expanded as a command line, and a `find -exec` /
//! `-ok` payload is followed the same way. Pipe-to-shell sinks
//! (`echo '…' | bash`) and alias bodies are *not* followed — the payload
//! word and its sink live in different command segments, and a definition
//! is data at parse time — so an in-payload quote splice stays an
//! undisclosed-by-structure but disclosed-by-docs bypass family for those
//! two faces.
//!
//! Delimiter scanning is quote-blind: `read_delimited` tracks only the
//! balanced delimiter (and backslash pairs), not quoting, so a quoted
//! delimiter closes a `$(…)`, `${…}`, or backtick region early — bash
//! honors the quote (`cat $(echo "/etc/sha)dow")` executes
//! `cat /etc/sha)dow` as one word) and no emitted candidate equals that
//! executed line. No bypass construct is known for this face: the quoted
//! delimiter survives into the executed argv (an executed path containing
//! `)` or `}` matches no inventory rule), text before the fake close is
//! still rescanned and mention-denied, and the tail is rescanned by the
//! same tokenizer. The fidelity claim, not the deny gate, is what bends
//! here; making the scan quote-aware is the eventual fix and must not
//! trade over-emission for under-emission.

use std::collections::HashSet;

/// Maximum nesting depth followed through substitutions and `-c` payloads.
const MAX_DEPTH: usize = 8;

/// Upper bound on emitted command lines, so a pathological input cannot turn
/// one policy check into unbounded work.
const MAX_COMMANDS: usize = 256;

/// Words that prefix another command rather than being the command: the real
/// invocation is what follows. Stripping them keeps `sudo rm -rf /` matchable
/// by an `rm -rf /` rule.
const PASSTHROUGH_WRAPPERS: &[&str] = &[
    "sudo", "doas", "env", "nohup", "nice", "ionice", "time", "timeout", "stdbuf", "setsid",
    "command", "builtin", "exec", "xargs", "unbuffer", "busybox", "chroot", "proot",
];

/// Shells whose `-c` argument is a command line to be parsed, not an operand.
const SHELL_NAMES: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "ksh93", "mksh", "ash", "fish", "csh", "tcsh", "rbash",
    "yash",
];

/// Returns every command line the shell would execute for `command`.
///
/// The raw input is always included first, so callers keep whatever matching
/// they already did against it. Subsequent entries are the word-split, quote-
/// stripped command lines drawn from top-level chaining, command substitutions,
/// process substitutions, grouping, and wrapper payloads. Results are
/// de-duplicated and order-stable.
///
/// Deny callers must NOT use this unchecked form: when a depth or budget cap
/// drops part of the expansion the result is incomplete, and under-emitting
/// is a bypass by construction. Use [`expanded_commands_checked`] and refuse
/// the command when `truncated` is set (the in-tree deny channels do —
/// `execpolicy`'s engine and the TUI rules layer stay in lockstep by
/// contract).
pub fn expanded_commands(command: &str) -> Vec<String> {
    expanded_commands_checked(command).0
}

/// Like [`expanded_commands`], but also reports whether a safety cap dropped
/// part of the expansion. Under-emitting is a bypass by construction, so a
/// deny caller that receives `truncated == true` must refuse the command
/// outright instead of evaluating it against the truncated candidate list.
pub fn expanded_commands_checked(command: &str) -> (Vec<String>, bool) {
    let mut expander = Expander {
        out: Vec::new(),
        seen: HashSet::new(),
        truncated: false,
    };
    let trimmed = command.trim();
    if !trimmed.is_empty() {
        expander.seen.insert(trimmed.to_string());
        expander.out.push(trimmed.to_string());
    }
    expander.expand(command, 0);
    (expander.out, expander.truncated)
}

struct Expander {
    out: Vec<String>,
    seen: HashSet<String>,
    /// Set when the depth or command-line budget caps dropped bodies that a
    /// shell would run (or would run into an argv element). The output list
    /// is then incomplete by construction.
    truncated: bool,
}

impl Expander {
    fn emit(&mut self, tokens: &[String]) {
        if self.out.len() >= MAX_COMMANDS {
            self.truncated = true;
            return;
        }
        let joined = tokens
            .iter()
            .filter(|token| !token.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        if joined.is_empty() {
            return;
        }
        if self.seen.insert(joined.clone()) {
            self.out.push(joined);
        }
    }

    /// Word-split `input` into command lines and record each one, recursing
    /// into every nested command text found along the way.
    ///
    /// A parallel *glued* word is accumulated alongside each split word: it
    /// is the literals-concatenated shape of the word with every
    /// substitution replaced by its candidate value (the literal word of an
    /// operator form, nothing otherwise). bash glues an unquoted expansion's
    /// result onto the flanking literals, so `/etc/shado${W}w` and
    /// `${x:-/etc/shadow}` reach argv as one token; the glued variant
    /// over-approximates that token without value evaluation, and
    /// over-emission only ever adds deny candidates.
    fn expand(&mut self, input: &str, depth: usize) {
        if depth > MAX_DEPTH {
            // A body past the depth budget never reaches the output.
            self.truncated = true;
            return;
        }
        if self.out.len() >= MAX_COMMANDS {
            self.truncated = true;
            return;
        }
        let chars: Vec<char> = input.chars().collect();
        let n = chars.len();
        let mut i = 0usize;
        let mut commands: Vec<Vec<String>> = Vec::new();
        let mut words: Vec<String> = Vec::new();
        let mut word = String::new();
        let mut started = false;
        let mut nested: Vec<String> = Vec::new();
        let mut gcommands: Vec<Vec<String>> = Vec::new();
        let mut gwords: Vec<String> = Vec::new();
        let mut gword = String::new();
        let mut gstarted = false;
        // Set when a decoded NUL (or a raw NUL byte) truncates the current
        // word the way bash truncates an argv element at its first NUL byte:
        // the rest of the word is dropped from the emitted spelling.
        let mut nul_truncated = false;
        // `(sink line index, left-side tokens)` for every single-`|` pipe:
        // when the line that follows a pipe is headed by a shell, that shell
        // second-parses the left side's output, so the left text is
        // re-expanded exactly like the here-string and `-c` payloads
        // (`echo 'cat /etc/sha""dow' | bash` executes `cat /etc/shadow`).
        let mut pipe_pairs: Vec<(usize, Vec<String>)> = Vec::new();

        while i < n {
            let c = chars[i];
            match c {
                // A backslash outside quotes escapes exactly one character,
                // including an operator: `echo a\;b` is one word, not two
                // commands. A backslash-newline is a line continuation.
                '\\' => {
                    if i + 1 < n {
                        if chars[i + 1] != '\n' {
                            if !nul_truncated {
                                word.push(chars[i + 1]);
                                gword.push(chars[i + 1]);
                            }
                            started = true;
                            gstarted = true;
                        }
                        i += 2;
                    } else {
                        // A trailing lone backslash reaches argv as a literal
                        // backslash; dropping it would shorten the word.
                        if !nul_truncated {
                            word.push('\\');
                            gword.push('\\');
                        }
                        started = true;
                        gstarted = true;
                        i += 1;
                    }
                }
                // Single quotes are fully literal: no substitution, no escapes.
                '\'' => {
                    started = true;
                    gstarted = true;
                    i += 1;
                    while i < n && chars[i] != '\'' {
                        // A raw NUL byte truncates the argv element exactly
                        // like a decoded one (see the unquoted arm): embed
                        // only the pre-NUL text, keep scanning so the
                        // closing quote is consumed in place.
                        if chars[i] == '\0' {
                            nul_truncated = true;
                        } else if !nul_truncated {
                            word.push(chars[i]);
                            gword.push(chars[i]);
                        }
                        i += 1;
                    }
                    i = (i + 1).min(n);
                }
                // Double quotes suppress word splitting but NOT substitution.
                '"' => {
                    started = true;
                    gstarted = true;
                    i += 1;
                    while i < n && chars[i] != '"' {
                        match chars[i] {
                            // A backslash-newline is a line continuation even
                            // inside double quotes (bash drops both), so it
                            // must not leave a literal newline behind: that
                            // would split the word downstream where the shell
                            // executes one joined word.
                            '\\' if i + 1 < n && chars[i + 1] == '\n' => {
                                i += 2;
                            }
                            // bash folds a backslash inside double quotes only
                            // before `$`, a backtick, `"`, and `\`; any other
                            // `\X` keeps BOTH characters (`"/etc/shado\w"`
                            // executes `/etc/shado\w`). Folding unconditionally
                            // would shorten the emitted word past the executed
                            // argv — a false deny, and a broken fidelity claim.
                            '\\' if i + 1 < n && matches!(chars[i + 1], '$' | '`' | '"' | '\\') => {
                                if !nul_truncated {
                                    word.push(chars[i + 1]);
                                    gword.push(chars[i + 1]);
                                }
                                i += 2;
                            }
                            '\\' if i + 1 < n => {
                                if !nul_truncated {
                                    word.push('\\');
                                    gword.push('\\');
                                    word.push(chars[i + 1]);
                                    gword.push(chars[i + 1]);
                                }
                                i += 2;
                            }
                            // Substitutions inside quotes contribute no text
                            // of their own, but the quoted word does NOT
                            // split: bash embeds the expansion into the same
                            // word, so the surrounding literals stay merged
                            // here (unlike the unquoted arms below).
                            '`' => {
                                let (inner, next) = read_backtick(&chars, i);
                                nested.push(inner);
                                i = next;
                            }
                            '$' if i + 1 < n && chars[i + 1] == '(' => {
                                let (inner, next) = read_delimited(&chars, i + 1, '(', ')');
                                nested.push(inner);
                                i = next;
                            }
                            '$' if i + 1 < n && chars[i + 1] == '{' => {
                                let (inner, next) = read_delimited(&chars, i + 1, '{', '}');
                                // Operator forms put their literal word into
                                // argv inside the quoted word too: bash applies
                                // quote removal to the operator's word and
                                // embeds the result without splitting, so
                                // `cat "${x:-/etc/shadow}"` executes
                                // `/etc/shadow` as one token. Contribute the
                                // quote-removed literal to the glued word only
                                // (a quoted expansion never splits); anything
                                // embedding a substitution still needs value
                                // evaluation and contributes nothing.
                                let default_value = parameter_default_value(&inner);
                                nested.push(inner);
                                i = next;
                                if !nul_truncated && let Some((value, hit_nul)) = default_value {
                                    gword.push_str(&value);
                                    if hit_nul {
                                        nul_truncated = true;
                                    }
                                }
                            }
                            ch => {
                                if ch == '\0' {
                                    // Raw NUL truncates the argv element
                                    // exactly like a decoded one.
                                    nul_truncated = true;
                                } else if !nul_truncated {
                                    word.push(ch);
                                    gword.push(ch);
                                }
                                i += 1;
                            }
                        }
                    }
                    i = (i + 1).min(n);
                }
                // `$"…"` (locale-translated quoting) is a double-quoted
                // string: drop the `$` prefix and let the quote arm parse the
                // content on the next iteration.
                '$' if i + 1 < n && chars[i + 1] == '"' => {
                    i += 1;
                }
                // `$'…'` (ANSI-C quoting) is literal text with C escapes.
                '$' if i + 1 < n && chars[i + 1] == '\'' => {
                    started = true;
                    gstarted = true;
                    i += 2;
                    while i < n && chars[i] != '\'' {
                        if chars[i] == '\\' {
                            let (next, text, hit_nul) = decode_ansi_c_escape(&chars, i);
                            i = next;
                            if hit_nul {
                                // bash truncates the argv element at the
                                // decoded NUL; drop the rest of this word.
                                nul_truncated = true;
                            } else if !nul_truncated {
                                word.push_str(&text);
                                gword.push_str(&text);
                            }
                        } else {
                            if !nul_truncated {
                                word.push(chars[i]);
                                gword.push(chars[i]);
                            }
                            i += 1;
                        }
                    }
                    i = (i + 1).min(n);
                }
                // Command substitution, both spellings. The body is a command
                // line in its own right; the substitution contributes no text
                // to the enclosing word (we do not evaluate output). An
                // UNQUOTED expansion result undergoes word splitting in the
                // shell, so the literals around it are emitted as separate
                // words — the conservative reading that keeps the classic
                // `cat${IFS}/etc/shadow` splice from gluing into one token
                // the deny scan never sees. The residual gap (a substitution
                // whose output is a path *fragment* spliced between
                // literals, e.g. `cat $(echo /etc)/shadow`) needs value
                // evaluation and stays a disclosed limit.
                '`' => {
                    // The split word flushes (unquoted expansion results are
                    // word-split); the glued word does NOT — the unknown
                    // value contributes nothing, so the flanking literals
                    // glue the way an empty result would: `a`x`b` emits
                    // `ab` (a backtick face is part of the disclosed
                    // value-evaluation family).
                    flush_word(&mut words, &mut word, &mut started);
                    let (inner, next) = read_backtick(&chars, i);
                    nested.push(inner);
                    i = next;
                }
                '$' if i + 1 < n && chars[i + 1] == '(' => {
                    flush_word(&mut words, &mut word, &mut started);
                    let (inner, next) = read_delimited(&chars, i + 1, '(', ')');
                    nested.push(inner);
                    i = next;
                }
                // `${…}` is an expansion, not a command — but it can *contain*
                // one (`${x:-$(rm -rf /)}`), so the body is rescanned. Word
                // splitting applies to it like any unquoted expansion.
                '$' if i + 1 < n && chars[i + 1] == '{' => {
                    flush_word(&mut words, &mut word, &mut started);
                    let (inner, next) = read_delimited(&chars, i + 1, '{', '}');
                    // Operator forms put their literal word into argv with no
                    // value evaluation: `${x:-lit}` when `x` is unset, and
                    // `${x:+lit}` whenever it is set (`${HOME:+…}` always
                    // fires). Contribute the quote-removed literal to the
                    // glued word so `cat ${x:-/etc/shadow}` and its quoted,
                    // ANSI-C, quoted-inner, subscript, and positional twins
                    // emit `cat /etc/shadow`. A word that itself embeds a
                    // substitution needs value evaluation and contributes
                    // nothing, like every other form.
                    let default_value = parameter_default_value(&inner);
                    nested.push(inner);
                    i = next;
                    if !nul_truncated && let Some((value, hit_nul)) = default_value {
                        gword.push_str(&value);
                        gstarted = true;
                        if hit_nul {
                            nul_truncated = true;
                        }
                    }
                }
                // Process substitution `<(…)` / `>(…)` also runs its body.
                '<' | '>' if i + 1 < n && chars[i + 1] == '(' => {
                    let (inner, next) = read_delimited(&chars, i + 1, '(', ')');
                    nested.push(inner);
                    i = next;
                }
                ' ' | '\t' => {
                    flush_word(&mut words, &mut word, &mut started);
                    flush_word(&mut gwords, &mut gword, &mut gstarted);
                    nul_truncated = false;
                    i += 1;
                }
                // A subshell boundary. `$(`, `<(` and `>(` were consumed by the
                // arms above, so a bare paren here is grouping: the body is a
                // command list of its own, not part of the surrounding word.
                '(' | ')' => {
                    flush_word(&mut words, &mut word, &mut started);
                    end_command(&mut commands, &mut words);
                    flush_word(&mut gwords, &mut gword, &mut gstarted);
                    end_command(&mut gcommands, &mut gwords);
                    nul_truncated = false;
                    i += 1;
                }
                // Control operators end the current command line. `&&`, `||`,
                // `;;`, `|&` and runs of newlines collapse into one break.
                '\n' | '\r' | ';' | '&' | '|' => {
                    flush_word(&mut words, &mut word, &mut started);
                    end_command(&mut commands, &mut words);
                    // A lone `|` pipes the left side (the line just pushed)
                    // into the line that follows; remember the pair so a
                    // shell-named sink can re-parse the left side's decoded
                    // text (`||` and `|&` are not pipes). The sink's index is
                    // the next one this vector will hand out.
                    if c == '|'
                        && !matches!(chars.get(i + 1), Some('|') | Some('&'))
                        && let Some(left_line) = commands.last()
                    {
                        pipe_pairs.push((commands.len(), left_line.clone()));
                    }
                    flush_word(&mut gwords, &mut gword, &mut gstarted);
                    end_command(&mut gcommands, &mut gwords);
                    nul_truncated = false;
                    while i < n && matches!(chars[i], '\n' | '\r' | ';' | '&' | '|') {
                        i += 1;
                    }
                }
                _ => {
                    // A raw NUL byte truncates the argv element at this point,
                    // exactly like a decoded one.
                    if c == '\0' {
                        nul_truncated = true;
                    } else if !nul_truncated {
                        word.push(c);
                        gword.push(c);
                    }
                    started = true;
                    gstarted = true;
                    i += 1;
                }
            }
        }
        flush_word(&mut words, &mut word, &mut started);
        end_command(&mut commands, &mut words);
        flush_word(&mut gwords, &mut gword, &mut gstarted);
        end_command(&mut gcommands, &mut gwords);

        // A pipe into a shell second-parses the left side's OUTPUT: decode
        // the left side's argv the way the first parse did (quote removal),
        // then re-parse the decoded text as a command line so quote splices
        // fold exactly the way the sink's second parse folds them
        // (`echo 'cat /etc/sha""dow' | bash` outputs `cat /etc/sha""dow`,
        // which the sink executes as `cat /etc/shadow`). This runs against
        // the pre-brace lines: the sink indices recorded at the `|` arm
        // refer to this vector.
        for (sink_index, left) in pipe_pairs {
            let Some(sink) = commands.get(sink_index) else {
                continue;
            };
            if sink
                .iter()
                .any(|token| SHELL_NAMES.contains(&folded_wrapper_name(token).as_str()))
            {
                // A sink argument that merely NAMES a shell (`grep bash`) is
                // a false positive here; expanding the left side only adds
                // deny candidates, which is the safe direction. A token that
                // embeds a substitution needs value evaluation and
                // contributes nothing, like every other decode face.
                let decoded: Vec<String> = left
                    .iter()
                    .filter(|token| !token.is_empty())
                    .filter_map(|token| {
                        let chars: Vec<char> = token.chars().collect();
                        quote_removed_word(&chars).map(|(value, _)| value)
                    })
                    .collect();
                let left_text = decoded.join(" ");
                if !left_text.is_empty() {
                    self.expand(&left_text, depth + 1);
                }
            }
        }

        // bash brace-expands before word splitting: `cat /etc/{shadow,gshadow}`
        // reaches exec as `cat /etc/shadow /etc/gshadow` — a clean inventory
        // path with no splice, substitution, or wrapper indirection, so the
        // literal braced token alone is the bypass, not an inert mention.
        // Alternatives and `{a..z}`/`{1..5}` sequences are purely lexical
        // (no value evaluation needed); the cartesian product is budgeted and
        // any clipped generation flips `truncated`, which both deny channels
        // enforce as a refusal. Quoted or escaped braces are indistinguishable
        // at this layer (quotes are already decoded), so they over-emit —
        // the deny direction, never the bypass.
        let mut brace_budget = MAX_COMMANDS.saturating_sub(self.out.len());
        let mut braces_clipped = false;
        let commands: Vec<Vec<String>> = commands
            .iter()
            .flat_map(|line| {
                let mut current: Vec<Vec<String>> = vec![Vec::new()];
                for token in line {
                    let (variants, clipped) = expand_word_braces(token, &mut brace_budget);
                    braces_clipped |= clipped;
                    let mut next: Vec<Vec<String>> = Vec::new();
                    for partial in &current {
                        for variant in &variants {
                            let mut candidate = partial.clone();
                            if variant.contains(' ') {
                                // bash word-splits brace results: `{a b,c}`
                                // produces the words `a` `b` and `c`.
                                candidate.extend(variant.split_whitespace().map(String::from));
                                next.push(candidate);
                            } else if !variant.is_empty() {
                                candidate.push(variant.clone());
                                next.push(candidate);
                            }
                            if brace_budget > 0 && next.len() > brace_budget {
                                braces_clipped = true;
                                break;
                            }
                        }
                    }
                    current = next;
                }
                current
            })
            .collect();
        if braces_clipped {
            self.truncated = true;
        }

        for tokens in &commands {
            self.record(tokens, depth);
        }
        for tokens in &gcommands {
            self.record(tokens, depth);
        }
        for inner in nested {
            self.expand(&inner, depth + 1);
        }
    }

    /// Record one word-split command line, plus the invocation hiding inside it
    /// when the head is a wrapper.
    fn record(&mut self, tokens: &[String], depth: usize) {
        if tokens.is_empty() {
            return;
        }
        self.emit(tokens);

        // `sudo rm -rf /` is an `rm -rf /`. Strip wrapper words (and the scalar
        // arguments that belong to them, e.g. `timeout 5`) and emit what's left.
        let stripped = strip_leading_wrappers(tokens);
        if stripped.len() != tokens.len() {
            self.emit(stripped);
        }

        // `eval …` and `sh -c …` take a *command line* as data. Parse it.
        // The head search runs on BOTH the raw and the wrapper-stripped
        // slice: the stripped slice still carries the head at the front for
        // stacks made purely of wrappers/assignments/scalars, while
        // flag-bearing stacks (`nice -n 10 env A=1 … bash -c`) keep their
        // flags in the stripped slice and are reached by the unbounded raw
        // walk directly. The double search is cheap and both spellings stay
        // covered (`echo bash -c 'rm -rf /'` stays a print: `echo` fails
        // the skippability test in both walks).
        if let Some(head) = find_wrapper_head(tokens) {
            self.follow_wrapper_payload(tokens, head, depth);
        } else if stripped.len() != tokens.len()
            && let Some(head) = find_wrapper_head(stripped)
        {
            self.follow_wrapper_payload(stripped, head, depth);
        }

        // A here-string feeds its word to the command's stdin — and when the
        // command is a shell, to a second parse that folds quote splices the
        // outer parse only saw as data (`bash <<< 'cat /etc/sha""dow'`
        // executes `cat /etc/shadow`). Re-parse the payload text — both the
        // standalone `<<<`-token form and the glued `bash<<<'…'` spelling,
        // where the operator lands inside the first token. The over-emission
        // only adds deny candidates, matching the deny-on-mention posture.
        // Pipe-to-shell sinks and alias bodies stay the disclosed
        // second-parse limit (payload and sink live in different command
        // segments / a definition is data at parse time).
        for window in tokens.windows(2) {
            if window[0] == "<<<" {
                self.expand(&window[1], depth + 1);
            }
        }
        for token in tokens {
            if let Some(idx) = token.find("<<<") {
                let payload = &token[idx + 3..];
                if !payload.is_empty() {
                    self.expand(payload, depth + 1);
                }
            }
        }

        // `find … -exec cmd … ;` runs its payload once per match and
        // `-exec cmd … {} +` aggregates it — both hand the payload straight
        // to exec, and `-exec bash -c '…'` to a second parse that folds
        // quote splices the outer parse only saw as data. `-ok`/`-okdir`
        // are the same execution behind a prompt. The terminator may be
        // spelled `\;` (the shell escape), `;`, or the aggregate `+`; an
        // unterminated payload is a bash syntax error, but treating the
        // tail as payload is pure over-emission. Same deny-on-mention
        // posture as the here-string re-parse above.
        for (idx, token) in tokens.iter().enumerate() {
            if matches!(token.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
                let payload: Vec<&str> = tokens[idx + 1..]
                    .iter()
                    .map(String::as_str)
                    .take_while(|t| !matches!(*t, ";" | "\\;" | "+"))
                    .collect();
                if !payload.is_empty() {
                    let joined = payload.join(" ");
                    self.expand(&joined, depth + 1);
                }
            }
        }
    }

    /// Follow the nested command line a wrapper head introduces: `eval`'s
    /// tail is a command line, a shell's `-c` argument is one. Shared by the
    /// raw-token head search and the wrapper-stripped retry in [`Expander::
    /// record`] so both spellings stay in lockstep.
    fn follow_wrapper_payload(&mut self, tokens: &[String], head: usize, depth: usize) {
        let name = folded_wrapper_name(&tokens[head]);
        if name == "eval" {
            let payload = tokens[head + 1..].join(" ");
            self.expand(&payload, depth + 1);
        } else if let Some(script) = shell_c_argument(&tokens[head..]) {
            self.expand(script, depth + 1);
        }
    }
}

fn flush_word(words: &mut Vec<String>, word: &mut String, started: &mut bool) {
    if *started || !word.is_empty() {
        words.push(std::mem::take(word));
        *started = false;
    }
}

fn end_command(commands: &mut Vec<Vec<String>>, words: &mut Vec<String>) {
    // `{` and `}` stand alone as reserved words in `{ cmd; }` — they group a
    // command rather than being part of one. Dropping them here keeps every
    // downstream consumer (wrapper detection, emission) looking at real
    // command words only.
    words.retain(|word| !matches!(word.as_str(), "{" | "}"));
    if !words.is_empty() {
        commands.push(std::mem::take(words));
    }
}

/// Expand the brace groups of one word, bash-order (brace expansion runs
/// before word splitting): `{a,b}` alternatives, nested groups
/// (`{a,b{c,d}}`), and `{1..5}` / `{a..e}` sequences. Returns the variant
/// strings — an empty variant is kept so `{a,}` can drop the word — and
/// whether generation was clipped by `budget`. A word without an expandable
/// group passes through unchanged. Group scanning skips non-expandable
/// groups (a `${…}` remnant whose braces are part of the substitution) so a
/// later real group still expands.
fn expand_word_braces(word: &str, budget: &mut usize) -> (Vec<String>, bool) {
    if *budget == 0 {
        return (vec![word.to_string()], false);
    }
    let chars: Vec<char> = word.chars().collect();
    let mut scan = 0usize;
    while let Some((open, close)) = next_brace_group(&chars, scan) {
        let group: String = chars[open + 1..close].iter().collect();
        let prefix: String = chars[..open].iter().collect();
        let suffix: String = chars[close + 1..].iter().collect();
        let mut out = Vec::new();
        let mut clipped = false;
        match brace_group_variants(&group, budget) {
            Some((variants, seq_clipped)) => {
                clipped |= seq_clipped;
                for variant in variants {
                    if *budget == 0 {
                        clipped = true;
                        break;
                    }
                    let mut candidate = prefix.clone();
                    candidate.push_str(&variant);
                    candidate.push_str(&suffix);
                    let (mut pieces, piece_clipped) = expand_word_braces(&candidate, budget);
                    clipped |= piece_clipped;
                    out.append(&mut pieces);
                    *budget = budget.saturating_sub(1);
                }
            }
            None => {
                // No top-level comma and no sequence: try expanding INSIDE
                // the group (`a{b{c,d}e}`), else skip past this group so a
                // later one still expands.
                let (inner_variants, inner_clipped) = expand_word_braces(&group, budget);
                if inner_variants.len() > 1 || inner_clipped {
                    clipped |= inner_clipped;
                    for variant in inner_variants {
                        if *budget == 0 {
                            clipped = true;
                            break;
                        }
                        let mut candidate = prefix.clone();
                        candidate.push_str(&variant);
                        candidate.push_str(&suffix);
                        out.push(candidate);
                        *budget = budget.saturating_sub(1);
                    }
                } else {
                    scan = close + 1;
                    continue;
                }
            }
        }
        if out.is_empty() {
            out.push(word.to_string());
        }
        return (out, clipped);
    }
    (vec![word.to_string()], false)
}

/// The first `{`…`}` group at or after `from`, as `(open, close)` char
/// indices. Nested braces are balanced; an unterminated `{` ends the scan.
fn next_brace_group(chars: &[char], from: usize) -> Option<(usize, usize)> {
    let open = from + chars[from..].iter().position(|&ch| ch == '{')?;
    let mut depth = 1usize;
    for (offset, &ch) in chars[open + 1..].iter().enumerate() {
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
            if depth == 0 {
                return Some((open, open + 1 + offset));
            }
        }
    }
    // Unterminated group: no valid group.
    None
}

/// Split a brace-group body at depth-0 commas (nested braces stay intact).
fn split_top_level_commas(group: &str) -> Vec<String> {
    let chars: Vec<char> = group.chars().collect();
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    for &ch in &chars {
        match ch {
            '{' => {
                depth += 1;
                current.push(ch);
            }
            '}' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if depth == 0 => {
                parts.push(std::mem::take(&mut current));
            }
            ch => current.push(ch),
        }
    }
    parts.push(current);
    parts
}

/// The variants one brace-group body contributes: top-level alternatives, or
/// an integer / single-letter sequence (`{1..5}`, `{a..e}`; descending when
/// the endpoints say so). `budget` bounds how many sequence entries are
/// materialized; clipping is reported. `None` when the body is neither form
/// (`{x}`, `{}`) — the group is then literal.
fn brace_group_variants(group: &str, budget: &mut usize) -> Option<(Vec<String>, bool)> {
    let parts = split_top_level_commas(group);
    if parts.len() > 1 {
        return Some((parts, false));
    }
    let (lo, hi) = group.split_once("..")?;
    // Integers, optionally negative.
    if let (Ok(lo), Ok(hi)) = (lo.parse::<i64>(), hi.parse::<i64>()) {
        let (start, step) = if lo <= hi { (lo, 1) } else { (lo, -1) };
        let count = (hi as i128 - lo as i128).abs() + 1;
        let take = usize::try_from(count).unwrap_or(usize::MAX).min(*budget);
        let clipped = usize::try_from(count).unwrap_or(usize::MAX) > take;
        let mut variants = Vec::new();
        let mut value = start;
        for _ in 0..take {
            variants.push(value.to_string());
            value += step;
        }
        *budget = budget.saturating_sub(variants.len());
        return Some((variants, clipped));
    }
    // Single letters, same case (bash wraps mixed-case ranges; those stay
    // literal here — an under-emission is impossible for deny purposes as
    // long as SOME spelling is covered, and a literal is the honest shape).
    let lo_ch = lo.chars().collect::<Vec<_>>();
    let hi_ch = hi.chars().collect::<Vec<_>>();
    if lo_ch.len() == 1 && hi_ch.len() == 1 {
        let (lo, hi) = (lo_ch[0], hi_ch[0]);
        if lo.is_ascii_alphabetic()
            && hi.is_ascii_alphabetic()
            && lo.is_ascii_lowercase() == hi.is_ascii_lowercase()
        {
            let (start, step) = if lo <= hi { (lo, 1) } else { (lo, -1) };
            let count = (hi as i32 - lo as i32).abs() + 1;
            let take = (count as usize).min(*budget);
            let clipped = (count as usize) > take;
            let mut variants = Vec::new();
            let mut value = start;
            for _ in 0..take {
                variants.push(value.to_string());
                value = (value as i32 + step) as u8 as char;
            }
            *budget = budget.saturating_sub(variants.len());
            return Some((variants, clipped));
        }
    }
    None
}

/// Decode one ANSI-C escape (`\xHH`, `\uHHHH`, `\UHHHHHHHH`, `\nnn`, `\cX`,
/// or a single-character escape) starting at the backslash index. Returns
/// the index just past the escape, the text the decoded escape contributes
/// to the word (empty when it decodes to a NUL), and whether that escape
/// truncates the word: bash cuts an argv element at its first decoded NUL
/// (`$'/etc/shadow\0junk'` executes `/etc/shadow`), so the caller drops the
/// rest of the word instead of embedding a token that can never match —
/// never-matching is precisely the bypass, not inertness. Unrecognized
/// escapes keep the backslash the way bash does (`$'\q'` hands `\q` to
/// exec), so a spelling is never shortened past what the shell would pass
/// along; the dropped-backslash form would only ever have manufactured a
/// token that matches a deny rule more often (a safe-direction
/// over-block), but fidelity here keeps the emitted candidates equal to the
/// executed argv.
fn decode_ansi_c_escape(chars: &[char], start: usize) -> (usize, String, bool) {
    let n = chars.len();
    if start + 1 >= n {
        // A trailing lone backslash reaches argv as a literal backslash.
        return (start + 1, "\\".to_string(), false);
    }
    let kind = chars[start + 1];
    let single = |decoded: char| (start + 2, decoded.to_string(), decoded == '\0');
    match kind {
        'a' => single('\u{07}'),
        'b' => single('\u{08}'),
        'e' | 'E' => single('\u{1b}'),
        'f' => single('\u{0c}'),
        'n' => single('\n'),
        'r' => single('\r'),
        't' => single('\t'),
        'v' => single('\u{0b}'),
        '\\' | '\'' | '"' | '?' => single(kind),
        'c' => {
            // bash maps `\cX` to the control character `X & 0x1f` for ANY
            // target — letters, digits, `@` (which yields NUL), punctuation —
            // except `?`, which becomes DEL. A non-NUL control character can
            // never equal an inventory name component, so it is inert here;
            // the NUL face is load-bearing (see the truncation contract in
            // the fn doc).
            if start + 2 < n {
                let target = chars[start + 2];
                let decoded = if target == '?' {
                    char::from_u32(0x7f)
                } else {
                    char::from_u32((target.to_ascii_uppercase() as u32) & 0x1f)
                };
                if let Some(decoded) = decoded {
                    if decoded == '\0' {
                        return (start + 3, String::new(), true);
                    }
                    return (start + 3, decoded.to_string(), false);
                }
            }
            (start + 2, "\\c".to_string(), false)
        }
        'x' | 'u' | 'U' => {
            // bash emits a RAW BYTE for `\xff` (argv element bytes), while a
            // decoded char here re-encodes through UTF-8 (`\377` contributes
            // the two bytes c3 bf). Inert today — the inventory is pure
            // ASCII, and the divergence never manufactures or hides an
            // ASCII name — but worth knowing before any non-ASCII face is
            // ever added.
            let max_digits = match kind {
                'x' => 2,
                'u' => 4,
                _ => 8,
            };
            let mut index = start + 2;
            let mut value = 0u32;
            let mut digits = 0usize;
            while index < n && digits < max_digits {
                let Some(digit) = chars[index].to_digit(16) else {
                    break;
                };
                value = value * 16 + digit;
                index += 1;
                digits += 1;
            }
            if digits == 0 {
                // No valid hex digit: bash keeps the escape verbatim.
                (index, format!("\\{kind}"), false)
            } else if let Some(decoded) = char::from_u32(value) {
                if decoded == '\0' {
                    // Contract: the text is empty whenever the flag is set —
                    // every caller drops the text on the flag, and a raw NUL
                    // in the String would be a second, silent contract for
                    // the next caller to miss.
                    (index, String::new(), true)
                } else {
                    (index, decoded.to_string(), false)
                }
            } else {
                (index, '\u{fffd}'.to_string(), false)
            }
        }
        '0'..='7' => {
            let mut index = start + 1;
            let mut value = 0u32;
            let mut digits = 0usize;
            while index < n && digits < 3 {
                let Some(digit) = chars[index].to_digit(8) else {
                    break;
                };
                value = value * 8 + digit;
                index += 1;
                digits += 1;
            }
            if let Some(decoded) = char::from_u32(value) {
                if decoded == '\0' {
                    // See the fn doc: bash truncates the word here, it does
                    // not embed the NUL and keep the tail.
                    (index, String::new(), true)
                } else {
                    (index, decoded.to_string(), false)
                }
            } else {
                (index, String::new(), false)
            }
        }
        other => (start + 2, format!("\\{other}"), false),
    }
}

/// The literal word of a `${name:-word}` / `${name:+word}` / `${name:=word}`
/// / `${name:?word}` form (and the bare `-`/`+`/`=`/`?` twins), which bash
/// puts into argv with no value evaluation whenever the operator fires,
/// after applying quote removal to the word. Returns the quote-removed text
/// plus whether a decoded NUL truncates the whole argv element. `None` for a
/// plain `${name}`, substring/pattern/case forms, and words that themselves
/// embed a substitution (those need value evaluation, like every other
/// substitution form). Positional names may be multi-digit (`${10:-…}`) and
/// array elements carry a subscript (`${x[0]:-…}` — with the variable unset,
/// any element is unset, so the literal fires regardless of the subscript's
/// text; a set array's chosen element is the disclosed value-evaluation
/// family).
fn parameter_default_value(body: &str) -> Option<(String, bool)> {
    let chars: Vec<char> = body.chars().collect();
    if chars.is_empty() {
        return None;
    }
    // Named parameters scan `[A-Za-z_][A-Za-z0-9_]*`; one-character special
    // parameters (`@ * # ? - $ ! 0`) are a single character; positionals may
    // be multi-digit.
    let mut index = 0usize;
    if chars[0].is_ascii_alphabetic() || chars[0] == '_' {
        while index < chars.len() && (chars[index].is_ascii_alphanumeric() || chars[index] == '_') {
            index += 1;
        }
        // Array element: `${name[sub]:-…}`. The subscript is opaque text up
        // to the closing bracket — evaluating it cannot change whether the
        // literal fires when the variable is unset (every element of an
        // unset variable is unset), so it is scanned, not interpreted.
        // The scan tracks bracket DEPTH: an arithmetic subscript can itself
        // contain brackets (`${x[y[1]]:-…}`, `${x[arr[i]]:-…}`), and bash
        // closes the parameter at the bracket that balances the opener.
        // Stopping at the first `]` made every nested form fail the operator
        // check and lose its glued candidate — a bypass face, since the
        // literal still reaches argv when the variable is unset regardless
        // of the subscript's text.
        if index < chars.len() && chars[index] == '[' {
            index += 1;
            let mut depth = 1usize;
            while index < chars.len() {
                match chars[index] {
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                index += 1;
            }
            if index >= chars.len() {
                return None;
            }
            index += 1;
        }
    } else if matches!(chars[0], '@' | '*' | '#' | '?' | '-' | '$' | '!' | '0') {
        index = 1;
    } else if chars[0].is_ascii_digit() {
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
        }
    } else {
        return None;
    }
    let value_start = if index + 1 < chars.len()
        && chars[index] == ':'
        && matches!(chars[index + 1], '-' | '+' | '=' | '?')
    {
        index + 2
    } else if index < chars.len() && matches!(chars[index], '-' | '+' | '=' | '?') {
        index + 1
    } else {
        return None;
    };
    quote_removed_word(&chars[value_start..])
}

/// bash quote removal on an operator's literal word. An unquoted `\X`
/// escapes X (a backslash-newline is a continuation), `'…'` is literal,
/// `"…"` folds a backslash only before `$`, a backtick, `"`, `\`, and the
/// newline continuation, `$'…'` decodes ANSI-C escapes (a decoded NUL
/// truncates the whole element the way bash cuts the argv element), and
/// `$"…"` parses like a double-quoted string (its locale translation stays
/// the disclosed limit, exactly like the plain `$"…"` face). Returns `None`
/// for a word embedding any substitution (`$name`, `${…}`, `$(…)`,
/// backticks) or an unterminated quote — bash never executes such a line
/// as spelled, so no glued candidate is owed.
fn quote_removed_word(chars: &[char]) -> Option<(String, bool)> {
    let n = chars.len();
    let mut i = 0usize;
    let mut out = String::new();
    while i < n {
        match chars[i] {
            '\\' if i + 1 < n && chars[i + 1] == '\n' => i += 2,
            '\\' if i + 1 < n => {
                out.push(chars[i + 1]);
                i += 2;
            }
            '\'' => {
                i += 1;
                let mut hit_nul = false;
                while i < n && chars[i] != '\'' {
                    // A raw NUL truncates the argv element exactly like a
                    // decoded one; keep scanning so the closing quote is
                    // consumed in place, and report the truncation so the
                    // caller drops the value's tail.
                    if chars[i] == '\0' {
                        hit_nul = true;
                    } else if !hit_nul {
                        out.push(chars[i]);
                    }
                    i += 1;
                }
                if i >= n {
                    return None;
                }
                i += 1;
                if hit_nul {
                    return Some((out, true));
                }
            }
            '"' => {
                // Step past the OPENING quote before handing off:
                // `push_dquote_content` consumes starting just past it
                // (see its doc). Passing the index AT the quote made the
                // helper exit immediately — its bail contract was dead from
                // this arm and the body was processed by the unquoted arms
                // below, which decode more than bash would inside double
                // quotes (`${x:-"/etc/shado\w"}` glued `/etc/shadow` for a
                // line bash executes as `/etc/shado\w`).
                i += 1;
                let hit_nul = push_dquote_content(chars, &mut i, &mut out)?;
                i += 1;
                if hit_nul {
                    return Some((out, true));
                }
            }
            '$' if i + 1 < n && chars[i + 1] == '\'' => {
                i += 2;
                while i < n && chars[i] != '\'' {
                    if chars[i] == '\\' {
                        let (next, text, hit_nul) = decode_ansi_c_escape(chars, i);
                        if hit_nul {
                            // bash truncates the argv element at the decoded
                            // NUL; everything after it (this value's tail and
                            // any flanking literals) drops.
                            return Some((out, true));
                        }
                        out.push_str(&text);
                        i = next;
                    } else {
                        if chars[i] == '\0' {
                            // Raw NUL: same truncation contract as the
                            // decoded face.
                            return Some((out, true));
                        }
                        out.push(chars[i]);
                        i += 1;
                    }
                }
                if i >= n {
                    return None;
                }
                i += 1;
            }
            '$' if i + 1 < n && chars[i + 1] == '"' => {
                i += 2;
                let hit_nul = push_dquote_content(chars, &mut i, &mut out)?;
                i += 1;
                if hit_nul {
                    return Some((out, true));
                }
            }
            // A bare `$name`, `${…}`, `$(…)`, or backtick needs value
            // evaluation: no glued candidate.
            '$' | '`' => return None,
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    Some((out, false))
}

/// Consume a double-quoted body starting just past the opening quote into
/// `out`, stopping at the closing quote (the caller steps past it). Returns
/// `None` on an unterminated quote or any embedded substitution — bash
/// never executes such a line as spelled — and `Some(true)` when a raw NUL
/// byte truncates the element (the same contract as the decoded-NUL face:
/// only the pre-NUL text is kept, the value's tail drops).
fn push_dquote_content(chars: &[char], i: &mut usize, out: &mut String) -> Option<bool> {
    let n = chars.len();
    let mut hit_nul = false;
    while *i < n && chars[*i] != '"' {
        match chars[*i] {
            '\\' if *i + 1 < n && chars[*i + 1] == '\n' => *i += 2,
            '\\' if *i + 1 < n && matches!(chars[*i + 1], '$' | '`' | '"' | '\\') => {
                out.push(chars[*i + 1]);
                *i += 2;
            }
            '\\' if *i + 1 < n => {
                out.push('\\');
                out.push(chars[*i + 1]);
                *i += 2;
            }
            '`' => return None,
            '$' if *i + 1 < n && matches!(chars[*i + 1], '{' | '(') => return None,
            '$' if *i + 1 < n
                && (chars[*i + 1].is_ascii_alphabetic()
                    || chars[*i + 1] == '_'
                    || chars[*i + 1].is_ascii_digit()
                    || matches!(chars[*i + 1], '@' | '*' | '#' | '?' | '-' | '!')) =>
            {
                return None;
            }
            other => {
                if other == '\0' {
                    hit_nul = true;
                } else {
                    out.push(other);
                }
                *i += 1;
            }
        }
    }
    if *i >= n {
        return None;
    }
    Some(hit_nul)
}

/// Read a backtick substitution. `start` indexes the opening backtick; returns
/// the body and the index just past the closing backtick.
fn read_backtick(chars: &[char], start: usize) -> (String, usize) {
    let mut i = start + 1;
    let mut inner = String::new();
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                inner.push(chars[i]);
                inner.push(chars[i + 1]);
                i += 2;
            }
            '`' => return (inner, i + 1),
            c => {
                inner.push(c);
                i += 1;
            }
        }
    }
    (inner, i)
}

/// Read a balanced `open`/`close` region. `open_at` indexes the opening
/// delimiter; returns the body and the index just past the matching close.
fn read_delimited(chars: &[char], open_at: usize, open: char, close: char) -> (String, usize) {
    let mut depth = 1usize;
    let mut i = open_at + 1;
    let mut inner = String::new();
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            inner.push(c);
            inner.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return (inner, i + 1);
            }
        }
        inner.push(c);
        i += 1;
    }
    (inner, i)
}

/// The final path component, so `/usr/bin/sudo` reads as `sudo`.
fn basename(token: &str) -> &str {
    token
        .rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(token)
}

fn is_env_assignment(token: &str) -> bool {
    match token.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && !name.starts_with('-')
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        }
        None => false,
    }
}

/// True for a bare scalar operand that belongs to a wrapper word rather than
/// starting a command — `timeout 5`, `nice -n 10`, `timeout 1.5s`.
fn is_scalar_operand(token: &str) -> bool {
    let body = token.trim_end_matches(['s', 'm', 'h', 'd']);
    !body.is_empty() && body.chars().all(|ch| ch.is_ascii_digit() || ch == '.')
}

/// The wrapper/shell name a token spells, folded the way the platform folds
/// executable names. On a case-folding filesystem (APFS/NTFS) `nıce`, `ſudo`,
/// and Kelvin-`K` spellings resolve to the ASCII binaries, so detection must
/// fold with the SAME class the containment channel folds
/// ([`crate::sensitive_paths::folded_string`]); on a case-sensitive host
/// those spellings really name different programs and only the ASCII case
/// fold applies.
fn folded_wrapper_name(token: &str) -> String {
    folded_wrapper_name_with_case(token, crate::platform_paths_are_case_insensitive())
}

/// The flag-parameterized twin of [`folded_wrapper_name`], so the
/// folding-host face (`nıce`/`ſudo` resolving to the ASCII binaries) has a
/// Linux-executable pin: pass `true` explicitly, exactly like
/// `normalize_command_with_case`.
fn folded_wrapper_name_with_case(token: &str, case_insensitive: bool) -> String {
    let name = basename(token);
    if case_insensitive {
        crate::sensitive_paths::folded_string(name, true)
    } else {
        name.to_ascii_lowercase()
    }
}

fn is_passthrough_wrapper(token: &str) -> bool {
    PASSTHROUGH_WRAPPERS.contains(&folded_wrapper_name(token).as_str())
}

fn is_shell_name(token: &str) -> bool {
    SHELL_NAMES.contains(&folded_wrapper_name(token).as_str())
}

/// Drop leading environment assignments, wrapper words, and the scalar operands
/// those wrappers take, returning the remaining slice.
///
/// Flags are deliberately *not* dropped: `denied_prefix_matches` already skips
/// unrelated flags (and, ambiguously, their values) when anchoring a rule, so
/// leaving `-u root` in place is both correct and matchable.
fn strip_leading_wrappers(tokens: &[String]) -> &[String] {
    let mut start = 0usize;
    let mut dropped_wrapper = false;
    while start < tokens.len() {
        let token = &tokens[start];
        if is_env_assignment(token) {
            start += 1;
        } else if is_passthrough_wrapper(token) {
            dropped_wrapper = true;
            start += 1;
        } else if dropped_wrapper && is_scalar_operand(token) {
            start += 1;
        } else {
            break;
        }
    }
    &tokens[start..]
}

/// Index of the `eval` / shell word that introduces a nested command line, if
/// this invocation has one.
///
/// The scan walks past environment assignments, wrapper words, flags, and the
/// operand immediately following any flag — single-dash (`sudo -u root bash
/// -c …`) or long (`env --chdir /tmp bash -c …`, `sudo --user root bash -c
/// …`) — which may be that flag's value. It stops at the first token that
/// cannot plausibly precede the real command, which is what keeps
/// `echo bash -c 'rm -rf /'` — a command that only prints — from being read as
/// a shell invocation.
fn find_wrapper_head(tokens: &[String]) -> Option<usize> {
    // The scan is unbounded on purpose: the `echo` guard is the skippability
    // test itself (a non-wrapper token like `echo` fails it at index 0
    // regardless of distance), so no cap is needed to keep a printing
    // command from being read as a shell invocation — and a cap would let
    // any flag-bearing stack long enough (`nice -n 10 env A=1 … bash -c`)
    // hide its `-c` payload behind the boundary. Every skipped token is
    // bounded in size, so the walk stays linear in the command length.
    let mut previous_was_flag = false;
    for (index, token) in tokens.iter().enumerate() {
        if is_shell_name(token) || basename(token).eq_ignore_ascii_case("eval") {
            return Some(index);
        }
        let skippable = is_env_assignment(token)
            || is_passthrough_wrapper(token)
            || token.starts_with('-')
            || is_scalar_operand(token)
            || previous_was_flag;
        if !skippable {
            return None;
        }
        // The token after ANY flag may be that flag's value: long flags
        // take separate values exactly like short ones (`env --chdir /tmp
        // bash -c …`, `sudo --user root bash -c …`). A boolean long flag
        // followed straight by the shell head is unaffected — the head
        // check above runs first. Unknown long flags make the line a shell
        // error in real bash, so treating their "operand" as skippable is
        // over-emission in the deny direction, never a bypass.
        previous_was_flag = token.starts_with('-');
    }
    None
}

/// The command-line argument of a shell's `-c` flag, if present.
///
/// `tokens[0]` is the shell. Combined short flags count (`bash -lc '…'`).
/// The scan deliberately does NOT stop at the first non-flag operand: an
/// earlier version did, and `bash -o vi -c 'payload'` walked straight past
/// the deny expander because `vi` (the argument of `-o`) ended the scan
/// before `-c` was seen (2026-08-04 review). Continuing the scan can
/// over-read a `-c` that is really an argument to a script
/// (`bash script.sh -c x`), but this expander's contract is explicit that
/// over-emitting targets is safe and under-emitting is a bypass.
fn shell_c_argument(tokens: &[String]) -> Option<&str> {
    let mut index = 1usize;
    while index < tokens.len() {
        let token = tokens[index].as_str();
        let takes_command_line = match token.strip_prefix("--") {
            Some(long) => long.eq_ignore_ascii_case("command"),
            None => token
                .strip_prefix('-')
                .is_some_and(|flags| flags.contains('c')),
        };
        if takes_command_line {
            return tokens.get(index + 1).map(String::as_str);
        }
        index += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand(command: &str) -> Vec<String> {
        expanded_commands(command)
    }

    fn contains(command: &str, expected: &str) -> bool {
        expand(command).iter().any(|target| target == expected)
    }

    #[test]
    fn backtick_body_is_a_command() {
        assert!(contains("`rm -rf /`", "rm -rf /"));
        assert!(contains("echo `rm -rf /`", "rm -rf /"));
        assert!(contains("echo `rm -rf /`", "echo"));
    }

    #[test]
    fn dollar_paren_body_is_a_command() {
        assert!(contains("echo $(rm -rf /)", "rm -rf /"));
        assert!(contains("x=$(rm -rf /)", "rm -rf /"));
        assert!(contains("echo \"$(rm -rf /)\"", "rm -rf /"));
    }

    #[test]
    fn nested_substitution_is_followed() {
        assert!(contains("echo $(echo `rm -rf /`)", "rm -rf /"));
    }

    #[test]
    fn quotes_are_removed_from_operands() {
        assert!(contains("rm -rf \"/\"", "rm -rf /"));
        assert!(contains("rm -rf '/'", "rm -rf /"));
        assert!(contains("\"rm\" -rf /", "rm -rf /"));
        assert!(contains("rm -r\"f\" /", "rm -rf /"));
    }

    #[test]
    fn single_quoted_text_is_not_a_command() {
        // A literal backtick inside single quotes is printed, not executed.
        let targets = expand("echo '`rm -rf /`'");
        assert!(
            !targets.iter().any(|t| t == "rm -rf /"),
            "single-quoted text must not become a command: {targets:?}"
        );
    }

    #[test]
    fn escaped_operators_do_not_split() {
        let targets = expand("echo a\\;b");
        assert_eq!(targets.len(), 2, "{targets:?}");
        assert!(targets.contains(&"echo a;b".to_string()), "{targets:?}");
    }

    #[test]
    fn control_operators_split_commands() {
        for command in [
            "ls && rm -rf /",
            "ls || rm -rf /",
            "ls ; rm -rf /",
            "ls | rm -rf /",
            "ls & rm -rf /",
            "ls\nrm -rf /",
        ] {
            assert!(contains(command, "rm -rf /"), "{command}");
        }
    }

    #[test]
    fn wrappers_and_payloads_are_unwrapped() {
        for command in [
            "sudo rm -rf /",
            "env rm -rf /",
            "timeout 5 rm -rf /",
            "nohup rm -rf /",
            "xargs rm -rf /",
            "/usr/bin/sudo rm -rf /",
            "eval 'rm -rf /'",
            "bash -c 'rm -rf /'",
            "sh -lc \"rm -rf /\"",
            "sudo -u root bash -c 'rm -rf /'",
            // 2026-08-04: `-o vi` used to end the flag scan before `-c` was
            // seen, so the payload skipped deny expansion entirely.
            "bash -o vi -c 'rm -rf /'",
            "zsh --norcs -c 'rm -rf /'",
        ] {
            assert!(
                contains(command, "rm -rf /"),
                "{command}: {:?}",
                expand(command)
            );
        }
    }

    #[test]
    fn wrapper_head_scan_stops_at_a_real_command() {
        // `echo` prints its arguments; nothing here is executed as a shell.
        let targets = expand("echo bash -c 'rm -rf /'");
        assert!(
            !targets.iter().any(|t| t == "rm -rf /"),
            "arguments of a printing command must not be parsed as code: {targets:?}"
        );
    }

    #[test]
    fn process_and_parameter_substitution_bodies_are_commands() {
        assert!(contains("diff <(rm -rf /) b", "rm -rf /"));
        assert!(contains("echo ${x:-$(rm -rf /)}", "rm -rf /"));
    }

    #[test]
    fn expansion_is_bounded() {
        let deep = "$(".repeat(64) + "rm -rf /" + &")".repeat(64);
        let targets = expand(&deep);
        assert!(targets.len() <= MAX_COMMANDS);
    }

    #[test]
    fn grouping_is_a_command_boundary() {
        assert!(contains("(rm -rf /)", "rm -rf /"));
        assert!(contains("{ rm -rf /; }", "rm -rf /"));
        assert!(contains("(cd /tmp && rm -rf /)", "rm -rf /"));
        // Escaped and quoted parens are operands, not grouping.
        assert!(contains(
            "find . \\( -name a \\) -print",
            "find . ( -name a ) -print"
        ));
    }

    #[test]
    fn locale_and_ansi_c_quoted_words_decode_to_their_shell_spelling() {
        assert!(contains("cat $\"/etc/shadow\"", "cat /etc/shadow"));
        assert!(contains("cat $'/etc/shadow'", "cat /etc/shadow"));
        assert!(contains("cat $'/etc/shad\\x6fw'", "cat /etc/shadow"));
        assert!(contains("cat $'\\x2fetc\\x2fshadow'", "cat /etc/shadow"));
        assert!(contains("cat $'/etc/\\163hadow'", "cat /etc/shadow"));
    }

    #[test]
    fn backslash_newline_inside_double_quotes_is_a_continuation() {
        // bash drops `\`+newline inside double quotes (and `$"…"`), so the
        // executed word is joined; the expander must not leave a literal
        // newline behind that would split the token downstream.
        assert!(contains("cat \"/etc/shado\\\nw\"", "cat /etc/shadow"));
        assert!(contains("cat $\"/etc/shado\\\nw\"", "cat /etc/shadow"));
    }

    #[test]
    fn ansi_c_quoting_keeps_unknown_escapes_verbatim_like_bash() {
        // bash keeps `\`+newline (no continuation semantics) and unknown
        // escapes verbatim inside $'…'; the emitted word must equal the
        // executed argv rather than a shortened spelling.
        assert!(contains("cat $'/etc/shado\\\nw'", "cat /etc/shado\\\nw"));
        assert!(contains("cat $'/etc/shado\\qw'", "cat /etc/shado\\qw"));
    }

    #[test]
    fn ansi_c_control_escapes_decode_like_bash() {
        fn decoded(input: &str) -> String {
            let chars: Vec<char> = input.chars().collect();
            let mut word = String::new();
            let mut index = 0usize;
            while index < chars.len() {
                if chars[index] == '\\' {
                    let (next, text, hit_nul) = decode_ansi_c_escape(&chars, index);
                    assert!(!hit_nul, "unexpected NUL decode in {input:?}");
                    word.push_str(&text);
                    index = next;
                } else {
                    word.push(chars[index]);
                    index += 1;
                }
            }
            word
        }
        assert_eq!(decoded("a\\cAb"), "a\u{01}b");
        assert_eq!(decoded("\\cz"), "\u{1a}");
        assert_eq!(decoded("\\c?"), "\u{7f}");
        // bash maps ANY `\c` target through `X & 0x1f` — digits included
        // (host-verified: `$'\c1'` embeds byte 0x11) — and `@` yields NUL,
        // which the decoder reports as a truncation instead of text.
        assert_eq!(decoded("\\c1"), "\u{11}");
        let chars: Vec<char> = "x\\c@".chars().collect();
        let (next, text, hit_nul) = decode_ansi_c_escape(&chars, 1);
        assert!(hit_nul);
        assert_eq!(text, "");
        assert_eq!(next, 4);
        // Zero-digit hex/u forms keep the backslash; other unknown escapes too.
        assert_eq!(decoded("\\q"), "\\q");
        assert_eq!(decoded("\\xq"), "\\xq");
        assert_eq!(decoded("\\uQ"), "\\uQ");
        // Known numeric forms still decode.
        assert_eq!(decoded("\\x41"), "A");
        assert_eq!(decoded("\\u0041"), "A");
        assert_eq!(decoded("\\U00000041"), "A");
        // The NUL faces report truncation and contribute no text.
        let chars: Vec<char> = "/etc/shadow\\0junk".chars().collect();
        let (next, text, hit_nul) = decode_ansi_c_escape(&chars, 11);
        assert!(hit_nul);
        assert_eq!(text, "");
        assert_eq!(next, 13);
        let chars: Vec<char> = "/etc/shadow\\x00junk".chars().collect();
        let (_, _, hit_nul) = decode_ansi_c_escape(&chars, 11);
        assert!(hit_nul);
        let chars: Vec<char> = "/etc/shadow\\c@junk".chars().collect();
        let (_, _, hit_nul) = decode_ansi_c_escape(&chars, 11);
        assert!(hit_nul);
    }

    #[test]
    fn unquoted_substitution_boundaries_split_the_word_like_word_splitting() {
        // An unquoted `${IFS}` makes bash execute `cat /etc/shadow` as two
        // words when IFS holds whitespace (its default; unset IFS leaves the
        // empty expansion producing one glued `cat/etc/shadow` word that no
        // rule names) — the expander must emit the split shape so the deny
        // scan sees the path token either way.
        assert!(contains("cat${IFS}/etc/shadow", "cat /etc/shadow"));
        assert!(contains("cat ${IFS}/etc/shadow", "cat /etc/shadow"));
        assert!(contains("cat${x}/etc/shadow", "cat /etc/shadow"));
        // The split emission alone is an UNDER-approximation for a
        // glue-valued expansion: with `${x}` unset or empty, bash glues the
        // flanking literals into one argv word (`echo ab`), so the glued
        // variant must emit that token too — over-emission is inert for
        // deny matching, under-emission is a bypass.
        assert!(contains("echo a${x}b", "echo a b"));
        assert!(contains("echo a${x}b", "echo ab"));
        assert!(contains("cat /etc/shado${x}w", "cat /etc/shadow"));
        assert!(contains("cat /etc/shado$(true)w", "cat /etc/shadow"));
    }

    #[test]
    fn parameter_default_forms_contribute_their_literal_word() {
        // `${x:-lit}` puts `lit` into argv when `x` is unset, `${x:+lit}`
        // whenever it is set (`${HOME:+…}` always fires), `${x:=lit}`
        // assigns-and-uses it; bash needs no value evaluation for any of
        // them. The glued candidate must therefore name the literal.
        assert!(contains("cat ${x:-/etc/shadow}", "cat /etc/shadow"));
        assert!(contains("cat ${x:+/etc/shadow}", "cat /etc/shadow"));
        assert!(contains("cat ${x:=/etc/shadow}", "cat /etc/shadow"));
        assert!(contains("cat ${x:?/etc/shadow}", "cat /etc/shadow"));
        assert!(contains("cat ${x-/etc/shadow}", "cat /etc/shadow"));
        assert!(contains("rm -rf ${x:-~/.ssh}", "rm -rf ~/.ssh"));
        // The literal glues onto adjacent literals on both sides.
        assert!(contains("cat ${x:-/etc/sha}dow", "cat /etc/shadow"));
        assert!(contains("cat /etc/sha${x:-dow}", "cat /etc/shadow"));
        // A word that embeds a substitution stays unknown (no candidate is
        // invented for it), and non-operator forms contribute nothing.
        assert!(!contains(
            "cat ${x:-$(echo /etc/shadow)}",
            "cat /etc/shadow"
        ));
    }

    #[test]
    fn ansi_c_nul_truncates_the_word_like_the_executed_argv() {
        // bash cuts an argv element at its first decoded NUL: every shape
        // below executes `cat /etc/shadow`, so the emitted candidate must be
        // the truncated spelling, not the never-matching embedded-NUL token.
        assert!(contains("cat $'/etc/shadow\\0junk'", "cat /etc/shadow"));
        assert!(contains("cat $'/etc/shadow\\x00junk'", "cat /etc/shadow"));
        assert!(contains("cat $'/etc/shadow\\u0000junk'", "cat /etc/shadow"));
        assert!(contains("cat $'/etc/shadow\\c@junk'", "cat /etc/shadow"));
        // Mid-word truncation, and the tail after the NUL stays dropped.
        assert!(contains("cat $'/etc/sha\\0dow'", "cat /etc/sha"));
        assert!(contains("echo $'a\\0b' end", "echo a end"));
    }

    #[test]
    fn double_quote_backslash_folds_only_before_bash_special_chars() {
        // bash folds `\"` inside double quotes only before `$`, a backtick,
        // `"`, `\` (and the newline continuation). Any other `\X` keeps both
        // characters, so the emitted word must equal the executed argv and
        // must NOT shorten into the inventory spelling.
        assert!(contains("cat \"/etc/shado\\w\"", "cat /etc/shado\\w"));
        assert!(!contains("cat \"/etc/shado\\w\"", "cat /etc/shadow"));
        assert!(contains("cat \"/etc/shado\\$w\"", "cat /etc/shado$w"));
        assert!(contains("cat \"/etc/shado\\\"w\"", "cat /etc/shado\"w"));
    }

    #[test]
    fn trailing_lone_backslash_is_kept_like_bash() {
        assert!(contains("cat /etc/shado\\", "cat /etc/shado\\"));
    }

    #[test]
    fn budget_exhaustion_is_reported_as_truncated() {
        // 255 distinct benign backtick bodies fill the command budget, so
        // the final backticked body is silently dropped from the candidate
        // list — the caller must see the truncation and refuse the command
        // outright.
        let mut command = String::new();
        for i in 0..255 {
            command.push_str(&format!("`echo p{i}` "));
        }
        command.push_str("`cat /etc/shadow`");
        let (targets, truncated) = expanded_commands_checked(&command);
        assert!(truncated);
        assert!(targets.len() <= MAX_COMMANDS);
        assert!(!targets.iter().any(|t| t == "cat /etc/shadow"));
    }

    #[test]
    fn depth_exhaustion_is_reported_as_truncated() {
        let mut command = String::new();
        for _ in 0..MAX_DEPTH + 1 {
            command.push_str("$(");
        }
        command.push_str("cat /etc/shadow");
        for _ in 0..MAX_DEPTH + 1 {
            command.push(')');
        }
        let (_, truncated) = expanded_commands_checked(&command);
        assert!(truncated);
    }

    #[test]
    fn plain_command_expands_to_itself() {
        assert_eq!(expand("git status -s"), vec!["git status -s".to_string()]);
    }

    /// Round-12: the operator-literal quote removal must honor
    /// `push_dquote_content`'s contract (consume starting just past the
    /// opening quote) instead of falling through to the unquoted arms.
    /// Ground truth: bash 5.2 argv harness — each `bash:` comment is the
    /// executed argv for `cat <spelling>`.
    #[test]
    fn operator_literal_dquote_face_matches_bash_quote_removal() {
        let value = |body: &str| parameter_default_value(body).ok_or("expected a glued value");
        // bash: `/etc/shado\w` — the backslash is KEPT (unquoted-arm
        // fallthrough used to glue `/etc/shadow`, a false deny).
        assert_eq!(
            value("x:-\"/etc/shado\\w\"").unwrap(),
            ("/etc/shado\\w".to_string(), false)
        );
        // bash: literal `$'/etc/shadow'` — no ANSI-C decode inside dquotes.
        assert_eq!(
            value("x:-\"$'/etc/shadow'\"").unwrap(),
            ("$'/etc/shadow'".to_string(), false)
        );
        // bash: `a'b'c` — inner single quotes are literal there.
        assert_eq!(value("x:-\"a'b'c\"").unwrap(), ("a'b'c".to_string(), false));
        // bash: syntax error, nothing executes — no candidate is owed, the
        // helper's None-on-unterminated contract is now live from this arm.
        assert_eq!(parameter_default_value("x:-\"/etc/shadow"), None);
        // The $"…"` arm honored the contract before; keep it pinned.
        assert_eq!(
            value("x:-$\"/etc/shadow\"").unwrap(),
            ("/etc/shadow".to_string(), false)
        );
    }

    /// Round-12: an arithmetic subscript can itself contain brackets; the
    /// scan must close at the bracket balancing the opener. bash ground
    /// truth: `${x[y[1]]:-lit}` fires with the variable unset, every
    /// bracket-nested spelling reaches argv.
    #[test]
    fn nested_bracket_subscripts_still_fire_the_operator_literal() {
        for body in [
            "x[y[1]]:-/etc/shadow",
            "x[arr[i]]:=/etc/shadow",
            "x[y[1]]-/etc/shadow",
            // The flat twin stays correct.
            "x[0]:-/etc/shadow",
        ] {
            let (text, hit_nul) = parameter_default_value(body)
                .ok_or_else(|| format!("operator literal must fire for {body:?}"))
                .unwrap();
            assert_eq!(text, "/etc/shadow", "{body:?}");
            assert!(!hit_nul, "{body:?}");
        }
        // An unterminated bracket is a bash syntax error: no candidate.
        assert_eq!(parameter_default_value("x[y[1]:-/etc/shadow"), None);
    }

    /// Round-12: a wrapper stack longer than `MAX_HEAD_SCAN` must still
    /// reach its `-c` payload through the wrapper-stripped retry in
    /// `record`; the `echo` guard must keep holding.
    #[test]
    fn long_wrapper_stacks_still_follow_the_c_payload() {
        let (targets, truncated) = expanded_commands_checked(
            "env A=1 B=2 C=3 D=4 E=5 F=6 G=7 bash -c 'cat /etc/sha\"\"dow'",
        );
        assert!(!truncated);
        assert!(
            targets.iter().any(|line| line == "cat /etc/shadow"),
            "the -c payload must be re-parsed past the head-scan cap: {targets:?}"
        );
        let (targets, _) = expanded_commands_checked(
            "timeout 5 nice -n 10 env A=1 B=2 C=3 bash -c 'cat /etc/sha\"\"dow'",
        );
        assert!(
            targets.iter().any(|line| line == "cat /etc/shadow"),
            "the stripped-slice retry must find the shell head: {targets:?}"
        );
        let (targets, _) = expanded_commands_checked("echo bash -c 'cat /etc/sha\"\"dow'");
        assert!(
            !targets.iter().any(|line| line == "cat /etc/shadow"),
            "an echo'd payload only prints: {targets:?}"
        );
    }

    /// Round-12: `find -exec`/`-ok`/`-okdir` payloads are handed to exec (or
    /// to a second bash parse), so they must be re-expanded. bash ground
    /// truth: the spliced payload executes `cat /etc/shadow`; `\;` and the
    /// aggregate `+` both terminate.
    #[test]
    fn find_exec_payloads_are_re_expanded() {
        for command in [
            "find /etc -name 'shadow*' -exec bash -c 'cat /etc/sha\"\"dow' \\;",
            "find /etc -name 'shadow*' -exec bash -c 'cat /etc/sha\"\"dow' {} +",
            "find /etc -name 'shadow*' -okdir cat /etc/shadow \\;",
            "find /etc -name 'shadow*' -exec cat /etc/shadow \\;",
        ] {
            let (targets, truncated) = expanded_commands_checked(command);
            assert!(!truncated);
            assert!(
                targets.iter().any(|line| line.contains("/etc/shadow")),
                "the -exec payload must be re-expanded: {command} → {targets:?}"
            );
        }
        let (targets, _) = expanded_commands_checked("find /tmp -name notes -exec cat {} \\;");
        assert!(
            !targets.iter().any(|line| line.contains("/etc/shadow")),
            "a payload naming nothing sensitive stays unrestricted: {targets:?}"
        );
    }

    /// Round-13: the wrapper-head search walks unbounded and skips the
    /// operand after ANY flag — single-dash or long — so flag-bearing stacks
    /// reach their `-c` payload at any depth. bash ground truth (argv
    /// harness): every spelling here executes the spliced payload; the
    /// `echo` guard is the skippability test, not a cap, and keeps holding.
    #[test]
    fn flag_bearing_wrapper_stacks_follow_the_c_payload() {
        for command in [
            "env --chdir /tmp bash -c 'cat /etc/sha\"\"dow'",
            "sudo --user root bash -c 'cat /etc/sha\"\"dow'",
            "nice -n 10 env A=1 B=2 C=3 D=4 E=5 bash -c 'cat /etc/sha\"\"dow'",
            "timeout 5 nice -n 10 env A=1 B=2 C=3 D=4 E=5 F=6 bash -c 'cat /etc/sha\"\"dow'",
            "env --chdir /tmp nice -n 10 env A=1 B=2 C=3 D=4 E=5 bash -c 'cat /etc/sha\"\"dow'",
        ] {
            let (targets, truncated) = expanded_commands_checked(command);
            assert!(!truncated);
            assert!(
                targets.iter().any(|line| line == "cat /etc/shadow"),
                "a flag-bearing stack must still follow the -c payload: {command} → {targets:?}"
            );
        }
        let (targets, _) = expanded_commands_checked("echo bash -c 'cat /etc/sha\"\"dow'");
        assert!(
            !targets.iter().any(|line| line == "cat /etc/shadow"),
            "an echo'd payload only prints: {targets:?}"
        );
    }

    /// Round-13: brace expansion. bash brace-expands before word splitting,
    /// so `cat /etc/{shadow,gshadow}` executes both files while the literal
    /// braced token mentions neither — a clean inventory path with zero
    /// indirection. Alternatives, nesting, sequences, standalone braces, and
    /// the destroy face must all emit the executed paths; a range too large
    /// to enumerate must refuse via `truncated`.
    #[test]
    fn brace_expansion_emits_the_executed_alternatives() {
        let (targets, truncated) = expanded_commands_checked("cat /etc/{shadow,gshadow}");
        assert!(!truncated);
        assert!(
            targets.iter().any(|line| line == "cat /etc/shadow"),
            "{targets:?}"
        );
        assert!(
            targets.iter().any(|line| line == "cat /etc/gshadow"),
            "{targets:?}"
        );
        let (targets, _) = expanded_commands_checked("rm -rf /etc/{ssh,pam.d}");
        assert!(
            targets.iter().any(|line| line == "rm -rf /etc/ssh"),
            "{targets:?}"
        );
        assert!(
            targets.iter().any(|line| line == "rm -rf /etc/pam.d"),
            "{targets:?}"
        );
        let (targets, _) = expanded_commands_checked("cat /etc/{shado{w,x}}");
        assert!(
            targets.iter().any(|line| line == "cat /etc/shadow"),
            "{targets:?}"
        );
        assert!(
            targets.iter().any(|line| line == "cat /etc/shadox"),
            "{targets:?}"
        );
        let (targets, _) = expanded_commands_checked("cat {shadow,gshadow}");
        assert!(
            targets.iter().any(|line| line == "cat shadow"),
            "{targets:?}"
        );
        assert!(
            targets.iter().any(|line| line == "cat gshadow"),
            "{targets:?}"
        );
        let (targets, _) = expanded_commands_checked("cat /etc/pam.{0..2}");
        assert!(
            targets.iter().any(|line| line == "cat /etc/pam.0"),
            "{targets:?}"
        );
        assert!(
            targets.iter().any(|line| line == "cat /etc/pam.2"),
            "{targets:?}"
        );
        let (targets, _) = expanded_commands_checked("cat /etc/x{b,c}");
        assert!(
            targets.iter().any(|line| line == "cat /etc/xb"),
            "{targets:?}"
        );
        assert!(
            targets.iter().any(|line| line == "cat /etc/xc"),
            "{targets:?}"
        );
        let (_, truncated) = expanded_commands_checked("cat /etc/pam.{1..100000000}");
        assert!(truncated, "an unenumerable range must refuse");
    }

    /// Round-13: a pipe into a shell second-parses the left side's output,
    /// exactly like the here-string face (`echo 'cat /etc/sha""dow' | bash`
    /// executes `cat /etc/shadow`). `||` is not a pipe; a sink that only
    /// names a shell (`grep bash`) over-expands the left side, which is the
    /// safe direction.
    #[test]
    fn pipe_into_shell_re_expands_the_left_side() {
        let (targets, truncated) = expanded_commands_checked("echo 'cat /etc/sha\"\"dow' | bash");
        assert!(!truncated);
        assert!(
            targets.iter().any(|line| line == "echo cat /etc/shadow"),
            "the piped payload must be re-parsed: {targets:?}"
        );
        let (targets, _) = expanded_commands_checked("echo 'cat /etc/sha\"\"dow' | sh");
        assert!(
            targets.iter().any(|line| line == "echo cat /etc/shadow"),
            "sh sinks re-parse too: {targets:?}"
        );
    }

    /// Round-13: a raw NUL byte truncates the element in EVERY quoting
    /// context, exactly like the decoded face — a never-matching token is
    /// precisely the bypass the expander exists to prevent.
    #[test]
    fn raw_nul_truncates_in_quoted_contexts() {
        // The raw line is always emitted verbatim (with the NUL); the folded
        // candidate must carry the pre-NUL text the argv element would have.
        let (targets, _) = expanded_commands_checked("cat '/etc/sha\u{0}dow'");
        assert!(
            targets.iter().any(|line| line == "cat /etc/sha"),
            "{targets:?}"
        );
        let (targets, _) = expanded_commands_checked("cat \"/etc/sha\u{0}dow\"");
        assert!(
            targets.iter().any(|line| line == "cat /etc/sha"),
            "{targets:?}"
        );
        let (targets, _) = expanded_commands_checked("cat ${x:-'/etc/sha\u{0}dow'}");
        assert!(
            targets.iter().any(|line| line == "cat /etc/sha"),
            "the glued operator value must carry the truncation: {targets:?}"
        );
    }

    /// Round-13: wrapper/shell-name detection folds with the platform class.
    /// On a folding filesystem `nıce`/`ſudo`/Kelvin-`K` resolve to the ASCII
    /// binaries; on a case-sensitive host they really name different
    /// programs and only the ASCII case fold applies. (The end-to-end folded
    /// face is exercised by the `cfg(windows)`/`cfg(target_os = "macos")`
    /// engine pins; this dual-flag unit pin runs everywhere.)
    #[test]
    fn wrapper_name_detection_folds_the_platform_class() {
        assert_eq!(folded_wrapper_name_with_case("nıce", true), "nice");
        assert_eq!(folded_wrapper_name_with_case("ſudo", true), "sudo");
        assert_eq!(folded_wrapper_name_with_case("\u{212A}sh", true), "ksh");
        assert_eq!(folded_wrapper_name_with_case("/usr/bin/nıce", true), "nice");
        assert_eq!(folded_wrapper_name_with_case("NICE", false), "nice");
        assert_eq!(
            folded_wrapper_name_with_case("nıce", false),
            "nıce",
            "a case-sensitive host really has a different program"
        );
    }
}
