//! The local page for questions: ask one, wait for it with or without a connection, and read the
//! answer with the pages it came from.

use super::find::looks_private;
use super::form_page::{find_field, own_page, STYLE};
use super::page::{describe_age, escape, local_link};
use crate::questions::{Question, QuestionId, Questions, State};
use crate::saved::now;
use anyhow::Result;
use skymux_proto::ask::{Answer, MAX_QUESTION_BYTES};
use std::time::Duration;
use url::Url;

/// How long the browser's request for news about a question is held.
const HOLD: Duration = Duration::from_secs(25);

const WHO_READS: &str =
    "The SkyMux server and the AI company Anthropic can read your question and \
    its answer. Leave out names, passwords and anything else that is private.";
const NO_SERVER: &str = "Questions need a SkyMux server, and SkyMux is running without one.";
const SEALED: &str = "Questions don't work with a sealed SkyMux server, because an AI company \
    would read them.";
const PRIVATE: &str = "This looks like it holds an email address or a card number. The server and \
    an AI company would read it, so SkyMux did not send it. Take that part out and ask again.";
const TOO_MANY: &str = "Five questions are waiting for an answer already. Wait for one, or remove \
    one, and ask again.";
const TOO_LONG: &str = "That question is too long. Try to ask it in a few sentences.";

fn to_hex(id: QuestionId) -> String {
    format!("{:032x}", u128::from_be_bytes(id))
}

fn from_hex(text: &str) -> Option<QuestionId> {
    let id = u128::from_str_radix(text, 16).ok()?;
    Some(id.to_be_bytes())
}

fn go_to(path: &str) -> String {
    format!(
        "HTTP/1.1 303 See Other\r\nLocation: {path}\r\nCache-Control: no-store\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

fn page(status: &str, refresh: &str, title: &str, body: &str) -> String {
    // The body goes in last, so nothing in it is taken for a placeholder.
    let html = include_str!("../ask.html")
        .replace("{style}", STYLE)
        .replace("{title}", title);
    let (start, end) = html.split_once("{body}").unwrap_or((&html, ""));
    own_page(status, refresh, &format!("{start}{body}{end}"))
}

fn ask_form(typed: &str) -> String {
    format!(
        "<form action=\"/ask\" method=\"post\"><label for=\"question\">Your question</label>\
         <textarea id=\"question\" name=\"question\" maxlength=\"{MAX_QUESTION_BYTES}\" required>\
         {}</textarea><button>Ask</button></form><small>{WHO_READS}</small>",
        escape(typed)
    )
}

fn not_sent(why: &str, typed: &str) -> String {
    let body = format!("<p>{why}</p>{}", ask_form(typed));
    page("400 Bad Request", "", "Your question was not sent", &body)
}

fn remove_button(question: &Question) -> String {
    format!(
        "<form action=\"/unask\" method=\"post\"><input type=\"hidden\" name=\"id\" value=\"{}\">\
         <button class=\"second\" aria-label=\"Remove {}\">Remove</button></form>",
        to_hex(question.id),
        escape(&question.text)
    )
}

fn summary(state: &State) -> &'static str {
    match state {
        State::Waiting => "waits for a connection",
        State::Sent(_) => "being answered",
        State::Answered(_) => "answered",
        State::Failed(_) => "no answer",
    }
}

fn question_list(questions: &[Question]) -> String {
    if questions.is_empty() {
        return String::new();
    }
    let rows = questions.iter().map(|question| {
        let age = Duration::from_secs(now().saturating_sub(question.asked_at));
        format!(
            "<li><a href=\"/ask?id={}\">{}</a><small>{}, {}</small>{}</li>",
            to_hex(question.id),
            escape(&question.text),
            describe_age(age),
            summary(&question.state),
            remove_button(question)
        )
    });
    let rows: String = rows.collect();
    format!("<h2>Earlier questions</h2><ul>{rows}</ul>")
}

/// The answer as text. What the model wrote is never read as HTML, and the only links are to pages
/// that the search found.
fn show_answer(answer: &Answer) -> String {
    let link = |index: &usize| {
        let source = answer.sources.get(*index)?;
        let href = escape(&local_link("/page", &source.url));
        let n = index + 1;
        Some(format!(
            "<a href=\"{href}\" aria-label=\"Source {n}\">{n}</a>"
        ))
    };
    let parts = answer.parts.iter().map(|part| {
        let links: String = part.sources.iter().filter_map(link).collect();
        escape(&part.text) + &links
    });
    let text: String = parts.collect();
    let mut html = format!("<p class=\"answer\">{}</p>", text.trim());
    if answer.sources.is_empty() {
        html.push_str("<p>Written by AI without a source. Check it before you rely on it.</p>");
        return html;
    }
    html.push_str("<p>Written by AI from these pages. Check them before you rely on it.</p><ul>");
    for (index, source) in answer.sources.iter().enumerate() {
        let url = Url::parse(&source.url).ok();
        let host = url.as_ref().and_then(Url::host_str).unwrap_or("");
        let title = match source.title.trim() {
            "" => host,
            title => title,
        };
        html.push_str(&format!(
            "<li class=\"source\">{}. <a href=\"{}\">{}</a><small>{}</small><small>{}</small></li>",
            index + 1,
            escape(&local_link("/page", &source.url)),
            escape(title),
            escape(host),
            escape(&source.quote)
        ));
    }
    html + "</ul>"
}

fn show_one(question: &Question) -> String {
    let asked = format!("<p>{}</p>", escape(&question.text));
    let more = format!(
        "<p><a class=\"button\" href=\"/ask\">Ask something else</a></p>{}",
        remove_button(question)
    );
    let (title, body, refresh) = match &question.state {
        State::Answered(answer) => ("Answer", show_answer(answer), String::new()),
        State::Failed(reason) => (
            "No answer",
            format!("<p class=\"answer\">{}</p>", escape(reason)),
            String::new(),
        ),
        State::Waiting | State::Sent(_) => {
            let (text, was) = if question.state != State::Waiting {
                (
                    "The server is looking for the answer. It goes on if your connection drops.",
                    "sent",
                )
            } else {
                (
                    "SkyMux sends your question as soon as there is a connection.",
                    "waiting",
                )
            };
            let id = to_hex(question.id);
            (
                "Finding the answer",
                format!(
                    "<p class=\"answer\" role=\"status\">{text} You can close this page and come back later.</p>"
                ),
                format!("Refresh: 1; url=/ask?id={id}&was={was}\r\n"),
            )
        }
    };
    page("200 OK", &refresh, title, &(asked + &body + &more))
}

/// The pages about questions.
pub(super) struct QuestionPages<'a> {
    pub(super) questions: &'a Questions,
    pub(super) has_relay: bool,
    pub(super) is_sealed: bool,
}

impl QuestionPages<'_> {
    /// Why no question can be asked now, if so.
    fn no_questions(&self) -> Option<&'static str> {
        if !self.has_relay {
            Some(NO_SERVER)
        } else {
            self.is_sealed.then_some(SEALED)
        }
    }

    /// The page for a new question, or the one that `query` names.
    pub(super) async fn show(&self, path: &str, query: &str) -> Result<Option<String>> {
        if path != "/ask" {
            return Ok(None);
        }
        let Some(id) = find_field(query.as_bytes(), "id") else {
            // On a phone other apps can open this page, so there it names no earlier question.
            let earlier = if self.questions.are_listed() {
                question_list(&self.questions.list().await?)
            } else {
                String::new()
            };
            let form = match self.no_questions() {
                Some(why) => format!("<p>{why}</p>"),
                None => {
                    "<p>Ask in one sentence. The search happens on the ground, and only the \
                     answer comes to you.</p>"
                        .to_string()
                        + &ask_form("")
                }
            };
            return Ok(Some(page(
                "200 OK",
                "",
                "Ask a question",
                &(form + &earlier),
            )));
        };
        let was = find_field(query.as_bytes(), "was");
        let mut changes = self.questions.changes();
        let held = tokio::time::Instant::now() + HOLD;
        loop {
            let list = self.questions.list().await?;
            let question = list.iter().find(|q| Some(q.id) == from_hex(&id));
            let Some(question) = question else {
                return Ok(Some(go_to("/ask")));
            };
            let is_news = match &question.state {
                State::Waiting => was.as_deref() != Some("waiting"),
                State::Sent(_) => was.as_deref() != Some("sent"),
                _ => true,
            };
            let change = tokio::time::timeout_at(held, changes.changed());
            if is_news || change.await.is_err() {
                return Ok(Some(show_one(question)));
            }
        }
    }

    /// Ask or remove a question.
    pub(super) async fn change(&self, path: &str, form: &[u8]) -> Result<Option<String>> {
        if path == "/unask" {
            let Some(id) = find_field(form, "id").as_deref().and_then(from_hex) else {
                return Ok(None);
            };
            self.questions.remove(id).await?;
            return Ok(Some(go_to("/ask")));
        }
        let text = find_field(form, "question").unwrap_or_default();
        if text.is_empty() {
            return Ok(Some(go_to("/ask")));
        }
        let why = self.no_questions();
        let why = why.or_else(|| looks_private(&text).then_some(PRIVATE));
        let why = why.or_else(|| (text.len() > MAX_QUESTION_BYTES).then_some(TOO_LONG));
        if let Some(why) = why {
            return Ok(Some(not_sent(why, &text)));
        }
        Ok(Some(match self.questions.add(text.clone()).await? {
            Some(id) => go_to(&format!("/ask?id={}", to_hex(id))),
            None => not_sent(TOO_MANY, &text),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skymux_proto::ask::{AnswerPart, Source};

    #[test]
    fn an_answer_is_only_text_and_links_to_its_sources() {
        let answer = Answer {
            parts: vec![AnswerPart {
                text: "<script>alert(1)</script>{title}".to_string(),
                sources: vec![0, 7],
            }],
            sources: vec![Source {
                url: "https://a.example/x?\"><img>".to_string(),
                title: "<b>A".to_string(),
                quote: "<i>".to_string(),
            }],
        };
        let html = show_answer(&answer);
        for tag in ["<script", "<img", "<b>", "<i>"] {
            assert!(!html.contains(tag), "{html}");
        }
        assert!(html.contains("/page?url=https%3A%2F%2Fa.example"), "{html}");
        let page = page("200 OK", "", "Answer", &html);
        assert!(page.contains("{title}"), "a placeholder in an answer stays");
    }
}
