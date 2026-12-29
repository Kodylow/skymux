---
name: Web page design rules
description: The owner's rules for text, UI, layout and behavior on SkyMux pages and apps, and what was removed because of them
---

`docs/design-system.md` has the colors, spacing, type and icons for every app and page, and a test keeps
them. These are the rules it can't check.

- **Text:** delete anything a person can act without. One term per concept. Plain, literal copy with no slogans, eyebrows, all caps, "X, not Y" phrasing or separator characters. Each fact once per page. Buttons name the exact action. Secondary explanations go behind an info button, because phones have no hover: the row keeps the one sentence people decide on, such as who can read what, and the button opens the rest. Inputs get one label.
- **UI:** as few elements and borders as possible, no nested borders, no colored left borders, no glows, gradients, pulsing or decorative icons. Color only for meaning. Badges only for exceptions. Logos instead of brand names.
- **Layout:** one shared page container on every page, no extra max widths on text, one dominant element per view, main content above the fold on a 14-inch laptop, controls next to what they change, no layout shift.
- **Behavior:** one filled primary button per view, whole rows clickable, summary first, no nested modals, tabs and filters in the URL.
- **Charts:** straight lines, square marks, isolated points always visible. Monospace only for literal machine text.

**Why:** the owner found the pages too wordy and busy and supplied these rules for all surfaces.

**How to apply:** apply a change to every sibling page. The home page demo, benchmark block on the home page, repeated download prompt and the dashboard's engine readouts were removed under these rules, so do not bring them back. Keep text that a person needs before paying, and privacy disclosures; do not shorten the privacy policy as a copy edit. Teal means on and orange is only the main action.

**Selling:** the owner wants the pages to convert, in the spirit of Alex Hormozi and Jason Lemkin: lead with the outcome, show proof beside the price, remove risk and effort, and give a clear reason to pick each plan. Use only true claims: no invented reviews, scarcity or discounts, and say that test numbers come from a simulated link.

**Check the released app first:** the website's downloads can be older than the source. Never advertise a feature or a free mode until it works in the version people download.

**With the design skills** (`emil-design-eng`, `apple-design` and the others in `AGENTS.md`):

- Keep SkyMux's look. The skills check it and polish it; they don't replace colors, fonts or layout. Ignore advice to add glass, gradients, springs everywhere or a signature flourish.
- Motion is rare: 100 to 160 ms for a press, about 200 ms for a change of state, `cubic-bezier(.23,1,.32,1)` on the web. No scroll reveals, and nothing slides when a page or popup only opens.
- Every button shrinks to 97% while pressed. With reduced motion it dims instead.
- Hover styles sit inside `@media(hover:hover)`, because phones keep them after a tap. What a person needs before a download, such as the Android version, is plain text and not a tooltip.
- Text at 200% must not make a page scroll sideways, and small text needs a contrast of 4.5:1.
- The home page has to fit in one round trip (see `web_pages.rs`), so pay for new styles by removing others. Express and visitor pages forbid all script, inline handlers included.
- In SwiftUI, put the 44-point size on a button's label with `skyMuxTapTarget()`. Around the button it adds space that doesn't react.
