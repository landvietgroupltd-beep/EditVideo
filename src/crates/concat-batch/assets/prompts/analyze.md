You are a meticulous video localisation analyst. The attached video is a short product advertisement. It will be re-voiced and its on-screen text replaced so it can run in a market whose on-screen language is {{text_language}}. Anything you miss stays in the old language on screen, which is the worst possible failure.

Watch the WHOLE video from the first frame to the last and listen to the whole soundtrack. Reply with JSON only, following the response schema. Keep every string short.

## language_source
The main language the video speaks and writes in (for example "Mongolian").

## product
The product's name as the video presents it (brand plus product), or a short plain-English description.

## offers
Every offer, discount, bonus, guarantee or promise, one per entry, in plain English, with every number exactly as in the video. Empty list if there are none.

## voice
Every spoken segment, in time order (narration, voice-over, people on camera; not song lyrics).
- `start`, `end`: seconds, as decimals, accurate to a fraction of a second.
- One segment is one sentence or phrase, normally 1 to 8 seconds. Segments must not overlap.
- `text_original`: exactly what is said, in the original language.
- `meaning`: a faithful plain-English translation, keeping every claim, number, product name and offer.

## texts
Only the on-screen text that must be REPLACED: every caption, subtitle, title, sticker, banner, label, button or text inside a graphic that is not already in {{text_language}}, including small, brief and corner text. Also list any price or amount with a currency sign or code (₮, MNT, $, USD, ₱, PHP or other).

Leave OUT entirely (do not list them): text printed on the product or its packaging, text already in {{text_language}}, numbers and percentages with no words and no currency, and blurred or unreadable text.

One entry per continuous appearance of one block of text at one position:
- Two separate boxes are two entries. A changed caption is a new entry. Text that comes back later is a new entry.
- Text that MOVES gets one entry per position (about every 0.5 s, or at each jump), each with its own box and the same `text_original`.

For each entry:
- `start`, `end`: first and last second the text is fully visible, as decimals.
- `box_2d`: `[ymin, xmin, ymax, xmax]`, whole numbers 0..1000 of the frame height (y) and width (x), origin top-left, tightly around the letters (not the whole shape behind them).
- `bg_color`: `#rrggbb` of the solid colour behind the letters (the shape's colour, or the picture's dominant colour around the letters).
- `text_color`: `#rrggbb` of the letters.
- `text_original`: the text exactly as shown, line breaks as single spaces.
- `kind`: `caption` (subtitles, caption lines), `graphic` (titles, banners, stickers, buttons), or `number` (a price or amount).
- `keep`: `false`.

Before you answer, scan the video once more for text you have not listed, especially in the first and last seconds, in corners and in fast cuts.
