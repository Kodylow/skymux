# Answers (test version)

On a very slow connection, finding something out takes a search page and several more, and each of them waits for the satellite many times. With Answers you send one question. An AI model searches the web on the ground, and a few kilobytes come back: a short answer, and the pages it came from.

This is off until whoever runs the relay turns it on, because every question costs them money.

## Ask

Open `http://127.0.0.1:8080/ask` on the device that runs SkyMux, and type a question.

- **You can lose the connection.** The question waits on your device until there is one. Once the server has it, the server works on without you, and the answer comes when you are back. It waits there for a day.
- **Up to five questions** can wait for an answer at once. A question goes only to the server you asked it on, so if you switch servers, ask again.
- **You can close the page.** On a computer, `/ask` lists your last 50 questions. On a phone other apps could read that list, so keep the page of your question open or bookmark it.
- **Check what matters.** An AI wrote the answer and can be wrong. Each part has the number of the page it came from, and that page opens in [Express](how-it-works.md#express-pages).

## What it can't do

- It only searches. It can't sign in, buy, book or send anything.
- It can't open a page that you name. Use Express for that.
- It doesn't remember earlier questions. Put everything into one.
- It doesn't work with [sealed Express](sealed-express.md), without a relay, or while the local proxy has a password.

## Who can read your question

- **Whoever runs the relay** can read the question and the answer. SkyMux doesn't log or store either there. The answer is in the server's memory until your device has it.
- **Anthropic**, the AI company, reads both, and its search service gets the words it searches for. It keeps them for 30 days with the default model, and longer if its safety checks flag something. Its terms for this service don't let it train on them without permission.
- **The Wi-Fi** sees only encrypted traffic to the relay. **Websites** don't hear from you or the relay, until you open one.

SkyMux doesn't send a question that looks like it holds an email address or a card number. It can miss things, so leave out anything private.

## Turn it on

You need an account with Anthropic's API, which is separate from a Claude subscription, and a key from its [console](https://platform.claude.com/). **Set a monthly spend limit there first.**

```bash
skymux relay --answers-key-file /etc/skymux/answers.key
```

On a host that hands out secrets as variables, such as Replit, set `SKYMUX_ANSWERS_KEY` instead.

`--answers-per-day`, 30 unless you change it, is the limit for everyone together. Someone with a pass or a paired device gets at most a quarter of it. The count starts again at midnight UTC, and when the relay restarts.

## What it costs

Estimates from Anthropic's list prices in December 2026. **Nobody has run a real question yet**, so set a low spend limit and look at your first bills.

| Model (`--answers-model`) | Usual question, 2 searches | Long one, 4 searches | 30 usual questions |
| --- | --- | --- | --- |
| `claude-opus-5-6` (default) | about $0.18 | about $0.70 | about $5.40 |
| `claude-sonnet-5-6` | about $0.10 | about $0.37 | about $3 |
| `claude-haiku-5-5` | about $0.02 | up to $0.12 | about $0.70 |

A search costs $0.01. Most of the rest is the text of the results, which the model reads again at each step: the table assumes 33,000 tokens read for the usual question and 155,000 for the long one. Tokens written add little, but nothing stops a question that the service pauses several times from writing up to 32,000 of them, or $0.64 with the default model. A smaller model costs less and makes more mistakes. The relay's log shows the tokens and searches of each question, never the question.

## How fast it is

Waiting time for one task: find something out from a search page and three more pages. Each page counts until its text shows, and reading takes no time at all, so a person needs longer than this for every column but the last. Chrome on simulated links, middle of 5 runs. The model is a stand-in that takes 15 seconds, which is a **guess**: nobody has timed the real one here.

| Link | Without SkyMux | SkyMux | Express | Answers |
| --- | --- | --- | --- | --- |
| 42 Mbps, 620 ms, 1% loss | 37 s | 21 s | 3 s | 16 s |
| 6 Mbps, 600 ms, 1% loss | 36 s | 22 s | 3 s | 16 s |
| 2 Mbps, 760 ms, 6% loss | 69 s | 55 s | 7 s | 16 s |
| 0.36 Mbps, 750 ms, 1% loss | 176 s | 135 s | 11 s | 16 s |
| 6 Mbps, there for 15 s of every minute (4 runs) | 336 s | 117 s | 4 s | 53 s |
| 6 Mbps, there for 5 s of every minute (4 runs) | none done in 10 minutes | 1 done in 10 minutes | 90 s | 60 s |

- In the last two rows tasks begin while the connection is there. Three of the four Express tasks in the fifth row fit into that first moment, and one took 51 s.
- The link adds about one second to whatever the model takes, on every link, and about 27 KB travel in place of 5 to 8 MB.
- **If you know which pages you need, Express is faster.** Answers helps when you would have to look for them, when they don't work in Express, or when you have a connection only for moments: the question leaves in the first one and the answer comes in a later one.

Measured on 2026-12-24 with a release build on a 4-core Linux container, up to nine runs at a time.
