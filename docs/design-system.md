# SkyMux design system

One look for the Android, iPhone and Mac apps, the browser extension, the website and Express pages.
`cargo test -p skymux-eval --test design` reads the tables below and fails when an app or page uses another
color, an unreadable pair or a gap that isn't on the scale. Change this file first, then what the test names.

**The idea: one switch, one state.** A passenger sees within a second whether SkyMux works, and what to do
if it doesn't. Everything else is one tap away.

## Color

| Role | Light | Dark | Use |
| --- | --- | --- | --- |
| bg | #FAF6EB | #102742 | Page and window |
| surface | #FFFDF7 | #183655 | Cards, rows, input fields |
| surface_2 | #F0E8D6 | #24496F | Quiet buttons, pressed rows, panels on the website |
| ink | #102742 | #FAF6EB | Text, icons, text buttons, focus ring |
| ink_muted | #3D4E66 | #C9D8E6 | Supporting text |
| line | #E3D9C3 | #2B4C6F | Dividers, never the only edge of a control |
| control_line | #647187 | #8FA4BE | Edge of an input, a switch that isn't live |
| action | #EF5429 | #EF5429 | The one main button of a view |
| on_action | #08192C | #08192C | Text on `action` |
| live | #0B7268 | #2DD4BF | SkyMux works: a live switch, a measured gain |
| on_live | #FFFFFF | #102742 | Thumb of a switch |
| caution | #8A5200 | #FBBF24 | Slow, or something to do |
| caution_soft | #FFF1D9 | #4A3A16 | Behind a caution message |
| danger | #B3261E | #FFB4AB | A failure, or the label of a button that removes something |
| danger_soft | #FCE8E6 | #4B262C | Behind a failure message |

- **Orange is the one thing to do. Teal means it works.** Nothing else is orange or teal. If a view has two
  orange buttons, one of them is wrong.
- Text buttons and links are ink. Links in text are underlined.
- No gradients, glows, tinted icons or colored borders.

## Space

4, 8, 12, 16, 24, 32, 48. No other value.

| Step | Between |
| --- | --- |
| 4 | A title and its second line |
| 8 | A label and its field, an icon and its word |
| 12 | Two buttons, an icon and its row's text |
| 16 | Inside a card, between cards |
| 24 | The screen's edge, text and the button that follows it |
| 32 | Sections of a screen, inside a large panel |
| 48 | Sections of a page |

An icon button may move 12 outward, so that its picture and not its touch area lines up with the text.
Drawings such as the race's phones, and fluid sizes in `%` or `vh`, are exempt.

## Type

| Style | Size / line | Weight | Android | Apple | Web |
| --- | --- | --- | --- | --- | --- |
| Display | 40 to 60 / 1.1 | 800 | | | `h1` |
| State | 28 / 32 | bold | `Text.State` | `.title` | `h2`, 800 |
| Title | 20 / 24 | 600 | `Text.Title` | `.title3` | card titles |
| Body | 16 / 24 | 400, 600 on buttons | `Text.Body` | `.body` | body |
| Small | 14 / 20 | 400 | `Text.Small` | `.subheadline`, Mac `.callout` | `.875rem` |

Apple's sizes are the system's own, so that text follows the person's setting. The website uses Archivo;
the apps and small pages use the system's font. Three weights only: 400, 600 and 800 (bold in the apps).

## Shape

| | Value |
| --- | --- |
| Corners | 12 for controls, 16 for cards, half the height for switches and chips. On the Mac, 8 and 12 |
| Depth | None. A card is lighter than the page. Only what floats over a page has a shadow: `0 8px 24px rgb(16 39 66/.16)` |
| Buttons, fields, rows | At least 56 high. On the Mac, 32 and rows 40 |
| Touch area | At least 48, on iPhone 44, on the Mac 32 |
| Main switch | 128 by 64, thumb 48, 8 from the edge |
| Small switch | 52 by 32, thumb 24, 4 from the edge. iPhone and Mac use the system's |

## Icons

- 24 box, 2 stroke, round ends, no fill, ink. On Apple's systems, the outline SF Symbol.
- A wing, `M1 5L31 3L17 30L15 17L5 19L11 14Z` in a 32 box, is the mark everywhere. The app icon is the
  orange wing on navy. `mobile/android/store/graphics/render.cjs` draws every PNG of it.
- An arrow to the right opens a screen. An arrow up and out opens another app. An arrow down unfolds below;
  on the web that is + and −. A bin removes.

## States

| | Default | Pressed | Focus | Off or waiting |
| --- | --- | --- | --- | --- |
| Button | Filled | Shrinks to 97%, or dims with reduced motion | Ink ring, 3 wide, 3 away | Keeps its place and says what it is doing: "Checking…" |
| Row | `surface` | `surface_2` | Ink ring | Hidden, never grey |
| Switch | Thumb where the person put it | | Ink ring | Track in `control_line` |

**The main switch: position is your choice, color is the truth.** The thumb moves at once. The track turns
teal only when traffic flows, so a teal switch is never a promise. While SkyMux connects, waits for a sign-in
or fails, the track stays grey, and the thumb carries the icon of what is wrong. Nothing below it moves when
an icon appears.

## Rules for a screen

1. One orange button, or none.
2. Rows open things and buttons do things. Rows that belong together share one card.
3. A folding row keeps its name. "Numbers", with an arrow, not "Show the numbers" and "Hide the numbers".
4. No sentence that repeats its title. "On" needs none.
5. Prices, permission texts, and who can read an Express page always stay visible.
6. It works at twice the text size, in the dark, and without color.
