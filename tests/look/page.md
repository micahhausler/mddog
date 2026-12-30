---
title: Look
tags: [one, two]
---

# Everything the page can draw

Plain **bold**, *italic*, ***both***, ~~struck~~, ~single~, `code`, **`bold code`**, <ins>ins</ins>, <kbd>Ctrl</kbd> + <kbd>C</kbd>, H<sub>2</sub>O and x<sup>2</sup>. A long-hyphenated-compound-word-that-wraps-at-its-hyphens and enough words after it that this paragraph takes three lines on the page, so its line height shows.
Soft break here, hard break  
and one\
more. Escapes: \*stars\*, \$5, &copy; &rarr;. An emoji 😀 👩‍👩‍👧, a flag 🇫🇷 and a shortcode :tada:.

[Web](https://example.com), [upper](HTTPS://EXAMPLE.COM), [local](page.md), [`code link`](https://example.com/c), <https://example.com/a>, https://example.com/x?a=1. and www.example.org, [top](#), [heading](#lists). ==Marked== text.

## Heading *with* `code` and a [link](https://example.com)
### Three
Text right under a heading.
#### Four
##### Five
###### Six

<h2 align="center">Centered heading</h2>
<h3 align="RIGHT">Right heading</h3>
<p align="center">Centered paragraph</p>
<div align="center">

Centered block

<p align="left">Left inside centered</p>

</div>

## Lists

1. One
   1. Nested one
      1. Deep one
         1. Deepest one
      2. Deep two
2. Two

   Loose paragraph

   # Heading in an item

   ---

   After a rule
- a
  - b
    - c
      - d

7. Seven
8. Eight

- [x] Done **bold** `code` [link](https://example.com)
- [ ] Open
- [ ]
  - [x] Nested

* [x] Loose done

* [ ] Loose open

+ [ ]
+ [x]
+ After empty tasks

## Quotes and alerts

> Quote with **bold** and [link](https://example.com)
>
> # First heading in a quote
>
> > Nested

> [!NOTE]
> Note text.

> [!TIP]
> Tip text.

> [!IMPORTANT]
> Important text.

> [!WARNING]
> ## Heading in an alert
> Warning text.

> [!CAUTION]
> Caution text that is long enough to need a second line inside of the box, so that the padding on the right side of it shows too.

> [!NOTE]
>
> > [!TIP]
> > Nested alerts are quotes on GitHub.

> [!WARNING]

> [!tip]- A folded callout with a title
> Folded text.

## Code

```rust
/// Doc comment.
fn main() -> Result<(), String> {
    let x: u32 = 0xff + 12; // a comment
	println!("a \"string\" {x}");
}
```

```
no language, and a line that is far too long for the page, so it needs to scroll sideways and to have a scroll bar under it, which takes its own room
```

```diff
- old
+ new
```

```ruby
puts :sym, /re+/, "a#{b}", nil
```

```json
{"key": [1, true, null, "s"]}
```

    indented code
      keeps its spaces and \$5
    $$
    x

> `\$` in quoted code, and \$5 beside it

## Tables

| Left | Center | Right | Plain |
|:--|:-:|--:|---|
| a | b | c | d |
| **bold** | `code` | a \| b | $x^2$ |
| A cell with so many words that it has to wrap onto a second line, or even onto a third one | short | 3 | [link](https://example.com) |

| A table that is far too wide | for | the | page |
|---|---|---|---|
| `a_very_long_unbreakable_code_span_that_does_not_wrap_anywhere` | `another_very_long_unbreakable_code_span_that_does_not_wrap` | `third_very_long_unbreakable_code_span` | x |

| ![in a cell](picture.svg) | Header |
|---|---|
| ![missing](missing.png) | a<br>b |

## Math

Inline $a+b=c$, $\frac{1}{2}$, $`x_1`$, $5 and $6, \$x\$ and $\text{a}$.

$$
\int_0^1 x\,dx = \frac{1}{2}
$$

$$ x = y $$

$$a_{1}+a_{2}+a_{3}+a_{4}+a_{5}+a_{6}+a_{7}+a_{8}+a_{9}+a_{10}+a_{11}+a_{12}+a_{13}+a_{14}+a_{15}+a_{16}+a_{17}+a_{18}+a_{19}+a_{20}+a_{21}+a_{22}+a_{23}+a_{24}+a_{25}+a_{26}+a_{27}+a_{28}+a_{29}+a_{30}+a_{31}+a_{32}$$

```math
E = mc^2
```

> $$
> q = 1
> $$

$$

```
$$
```

An unmatched pair above, then *emphasis* and `code`.

## Images

![block](picture.svg)

![alt text of a missing one](missing.png) and text beside it.

<picture><source media="(prefers-color-scheme: dark)" srcset="dark.svg"><img src="picture.svg" width="40" height="30" alt="p"></picture>

<img src="picture.svg" width="50" height="30" align="right"> Text beside an aligned image.

## HTML

<details>
<summary>Closed <b>summary</b></summary>

Hidden.

</details>

<details open>
<summary>Open summary</summary>

Shown.

</details>

<div>Loose text in a div</div>

<div>first <b>loose</b> text
<p>then a paragraph</p>
and loose again</div>

<script>alert("shown as text")</script>
<style>p { color: red }</style>

<pre>
kept   spaces \$x and $y$
</pre>

<blockquote>HTML quote</blockquote>

<ul><li>html item</li><li>second</li></ul>

<table><tr><th>H</th></tr><tr><td align="right">cell</td></tr></table>

<ruby>漢<rt>かん</rt></ruby> after ruby, https://example.com/in"quote.

<p>An unclosed <a href="https://example.com">link and <b>bold

A new paragraph that is plain.

<dl><dt>Term</dt><dd>Definition</dd></dl>

<hr>

Text after a rule.

- item before a rule

---

## עברית ראשונה

טקסט בעברית with English inside וגם 123 מספרים.

- פריט ראשון
- [x] פריט שני

1. פריט ממוספר

> ציטוט בעברית

<div dir="rtl">

English in a right-to-left block.

- item

</div>

中文段落和日本語のテキスト，混排 **粗体** text.

## Footnotes

First[^1], named[^note], and first again[^1].

[^1]: The first note.
[^note]: A **named** note.

    With a second paragraph.
