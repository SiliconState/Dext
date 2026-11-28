/// Append-only formatter for provider reasoning previews and saved summaries.
/// Hold back only constructs whose display depends on later input.
pub(crate) struct ReasoningSummary {
    whitespace: String,
    newlines: usize,
    separator: Separator,
    comment: Comment,
    ticks: usize,
    code_span: Option<usize>,
    star: bool,
    line_empty: bool,
    in_bold: bool,
    bold_heading: bool,
    heading_closed: bool,
    // Escaped Markdown punctuation is emitted literally, even across frames.
    escape: bool,
}

impl Default for ReasoningSummary {
    fn default() -> Self {
        Self {
            whitespace: String::new(),
            newlines: 0,
            separator: Separator::None,
            comment: Comment::None,
            ticks: 0,
            code_span: None,
            star: false,
            line_empty: true,
            in_bold: false,
            bold_heading: false,
            heading_closed: false,
            escape: false,
        }
    }
}

#[derive(Default)]
enum Separator {
    #[default]
    None,
    Paragraph,
    // A comment immediately after a heading is a separator only before another
    // heading or at EOF. Keep its literal form until that decision is possible.
    Heading {
        literal: String,
        paragraph: bool,
    },
}

#[derive(Default)]
enum Comment {
    #[default]
    None,
    Opener(usize),
    Empty {
        whitespace: String,
        dashes: usize,
    },
    Literal(usize),
}

impl ReasoningSummary {
    pub(crate) fn push(&mut self, input: &str) -> String {
        let mut out = String::new();
        for ch in input.chars() {
            self.scan(ch, &mut out);
        }
        out
    }

    fn scan(&mut self, ch: char, out: &mut String) {
        match std::mem::take(&mut self.comment) {
            Comment::None => {
                if ch == '<' && !self.escape {
                    self.finish_ticks();
                    if self.code_span.is_none() {
                        self.comment = Comment::Opener(1);
                        return;
                    }
                }
                self.text(ch, out);
            }
            Comment::Opener(n) => {
                if ch == ['<', '!', '-', '-'][n] {
                    if n < 3 {
                        self.comment = Comment::Opener(n + 1);
                    } else if self.newlines >= 2
                        || matches!(self.separator, Separator::Paragraph)
                        || (matches!(self.separator, Separator::None)
                            && self.heading_closed
                            && !self.star)
                    {
                        self.comment = Comment::Empty {
                            whitespace: String::new(),
                            dashes: 0,
                        };
                    } else {
                        self.literal("<!--", out);
                        self.comment = Comment::Literal(0);
                    }
                } else {
                    self.literal(&"<!--"[..n], out);
                    self.scan(ch, out);
                }
            }
            Comment::Empty {
                mut whitespace,
                mut dashes,
            } => {
                if dashes == 0 && ch.is_whitespace() {
                    whitespace.push(ch);
                    self.comment = Comment::Empty { whitespace, dashes };
                } else if dashes < 2 && ch == '-' {
                    dashes += 1;
                    self.comment = Comment::Empty { whitespace, dashes };
                } else if dashes == 2 && ch == '>' {
                    if matches!(self.separator, Separator::None)
                        && self.heading_closed
                        && !self.star
                    {
                        let mut literal = std::mem::take(&mut self.whitespace);
                        literal.push_str("<!--");
                        literal.push_str(&whitespace);
                        literal.push_str("-->");
                        self.separator = Separator::Heading {
                            literal,
                            paragraph: std::mem::take(&mut self.newlines) >= 2,
                        };
                    } else {
                        self.clear_whitespace();
                        self.separator = Separator::Paragraph;
                    }
                } else {
                    self.literal("<!--", out);
                    self.literal(&whitespace, out);
                    self.literal(&"--"[..dashes], out);
                    self.text(ch, out);
                    self.comment = Comment::Literal(if ch == '-' { 2 } else { 0 });
                }
            }
            Comment::Literal(dashes) => {
                self.text(ch, out);
                if ch != '>' || dashes < 2 {
                    self.comment =
                        Comment::Literal(if ch == '-' { (dashes + 1).min(2) } else { 0 });
                }
            }
        }
    }

    fn literal(&mut self, text: &str, out: &mut String) {
        for ch in text.chars() {
            self.text(ch, out);
        }
    }

    fn finish_ticks(&mut self) {
        let run = std::mem::take(&mut self.ticks);
        if run != 0 {
            match self.code_span {
                None => self.code_span = Some(run),
                Some(open) if open == run => self.code_span = None,
                Some(_) => {}
            }
        }
    }

    fn clear_whitespace(&mut self) {
        self.whitespace.clear();
        self.newlines = 0;
    }

    fn flush_whitespace(&mut self, marker: bool, out: &mut String) {
        match std::mem::take(&mut self.separator) {
            Separator::Paragraph => {
                out.push_str("\n\n");
                self.line_empty = true;
            }
            Separator::Heading { literal, paragraph } => {
                if marker || paragraph {
                    out.push_str("\n\n");
                    self.line_empty = true;
                } else {
                    out.push_str(&literal);
                    self.line_empty = false;
                }
                if marker {
                    self.clear_whitespace();
                }
                self.heading_closed = false;
            }
            Separator::None => {
                if marker
                    && self.heading_closed
                    && (self.whitespace.is_empty() || self.newlines != 0)
                {
                    for _ in 0..self.newlines.max(2) {
                        out.push('\n');
                    }
                    self.line_empty = true;
                    self.clear_whitespace();
                }
            }
        }
        self.line_empty |= self.newlines > 0;
        out.push_str(&self.whitespace);
        self.clear_whitespace();
    }

    fn text(&mut self, ch: char, out: &mut String) {
        let escaped = std::mem::take(&mut self.escape) && ch.is_ascii_punctuation();
        if ch == '*' && self.star {
            self.star = false;
            let marker = self.code_span.is_none();
            self.flush_whitespace(marker, out);
            let closed = marker && self.in_bold && self.bold_heading;
            if marker {
                if !self.in_bold {
                    self.bold_heading = self.line_empty;
                }
                self.in_bold = !self.in_bold;
            }
            self.heading_closed = closed;
            self.line_empty = false;
            out.push_str("**");
            return;
        }
        if self.star {
            self.star = false;
            self.flush_whitespace(false, out);
            out.push('*');
            self.heading_closed = false;
            self.line_empty = false;
        }
        if ch != '`' || escaped {
            self.finish_ticks();
        }
        match ch {
            '*' if !escaped => self.star = true,
            ch if ch.is_whitespace() => {
                self.newlines += usize::from(ch == '\n');
                self.whitespace.push(ch);
            }
            ch => {
                self.flush_whitespace(false, out);
                self.ticks += usize::from(ch == '`' && !escaped);
                self.escape = ch == '\\' && !escaped && self.code_span.is_none();
                out.push(ch);
                self.heading_closed = false;
                self.line_empty = false;
            }
        }
    }

    pub(crate) fn finish(mut self) -> String {
        let mut out = String::new();
        match std::mem::take(&mut self.comment) {
            Comment::Opener(n) => self.literal(&"<!--"[..n], &mut out),
            Comment::Empty { whitespace, dashes } if dashes > 0 => {
                self.literal("<!--", &mut out);
                self.literal(&whitespace, &mut out);
                self.literal(&"--"[..dashes], &mut out);
            }
            Comment::Empty { .. } => self.clear_whitespace(),
            Comment::None | Comment::Literal(_) => {}
        }
        if self.star {
            self.flush_whitespace(false, &mut out);
            out.push('*');
        } else if matches!(self.separator, Separator::None) {
            out.push_str(&self.whitespace);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_summary_keeps_streaming_after_split_separators() {
        for (raw, expected) in [
            ("first\n\n\n<!-- -->second\n\n<!-- -->", "first\n\nsecond"),
            (
                "**first** <!-- -->  **second****third**",
                "**first**\n\n**second**\n\n**third**",
            ),
            ("**first**<!-- --> other", "**first**<!-- --> other"),
            (
                "``**x**<!-- -->``\n\n<!-- -->café",
                "``**x**<!-- -->``\n\ncafé",
            ),
            ("**first**\n\n<!-- -->\n  body", "**first**\n\n\n  body"),
            (
                "**first**<!-- -->inline **bold****next**",
                "**first**<!-- -->inline **bold****next**",
            ),
            (r"\`not code", r"\`not code"),
            ("\\`not code\n\n<!-- -->second", "\\`not code\n\nsecond"),
        ] {
            let mut formatter = ReasoningSummary::default();
            let mut out = String::new();
            for ch in raw.chars() {
                out.push_str(&formatter.push(ch.encode_utf8(&mut [0; 4])));
            }
            out.push_str(&formatter.finish());
            assert_eq!(out, expected);
        }
    }
}
