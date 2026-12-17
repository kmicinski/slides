// Peel a slide's code off into Peel, the course's editor: the class is
// following along there, and sees it at once.
//
// Every code block of a language Peel runs gets a small 🍊 button, which
// peels off that block; E peels off the slide on screen: its blocks, one
// after the other, as the one program a slide builds up between its
// bullets; or, with text selected on the slide, just what is selected.
// Peel opens (once: the same window is sent each next snippet) with that
// code as a little project of its own, named for the deck and the slide.
//
// What Peel is sent is a link: the program in base64 after #peel=, and
// then, as a query has them, its language, where it is from, and for a
// problem what to tell the class and which lines are theirs.
//
// A slide headed "Peel #3" is problem 3: its first paragraph is what the
// class is told, and the lines marked in its code (```python [4-5]) are the
// ones that are theirs to write. The author forks it for them in Peel.
//
// Only someone signed in to this site is shown any of it: the link leads
// to Peel's host page, which is the instructor's.
(function () {
  var root = document.documentElement;
  var PEEL = root.dataset.peel || "https://peel.kmicinski.com"; // where Peel is,
  var ENTER = root.dataset.peelEnter || "/host"; // and the way in for its host
  var LANGUAGES = { python: "python", py: "python", racket: "racket", scheme: "racket", rust: "rust", rs: "rust", puffin: "puffin" };
  var place = /\/deck\/([^/]+)\/(live|thumb)?$/.exec(location.pathname);
  if (!window.Reveal || !place || place[2]) return; // the player only: not the editor's preview

  var languageOf = function (code) {
    return Array.prototype.map.call(code.classList, function (name) { return LANGUAGES[name.replace(/^language-/, "")]; }).filter(Boolean)[0];
  };
  var blocks = function (slide) {
    return Array.prototype.filter.call(slide.querySelectorAll("pre > code"), function (code) { return languageOf(code) && !code.closest("aside"); });
  };
  // the code as written: reveal lays a numbered block out as a table, a row to a line
  var textOf = function (code) {
    var rows = code.querySelectorAll("td.hljs-ln-code");
    var text = rows.length ? Array.prototype.map.call(rows, function (row) { return row.textContent.replace(/\s+$/, ""); }).join("\n") : code.textContent;
    return text.replace(/\s+$/, "") + "\n";
  };
  var numberOf = function (slide) {
    var heading = slide.querySelector("h1, h2, h3");
    var number = heading && /^\s*Peel\s*#?\s*(\d+)/i.exec(heading.textContent);
    return number && Number(number[1]);
  };

  // What Peel is sent for a slide: all of its code (in its first block's
  // language), or the one block `only`.
  function snippet(slide, only) {
    var at = Reveal.getIndices(slide);
    var all = blocks(slide);
    var code = only || all[0];
    var language = languageOf(code);
    var whole = !only || all.length === 1;
    var parts = whole ? all.filter(function (block) { return languageOf(block) === language; }) : [only];
    var number = whole && numberOf(slide);
    var text = parts.map(textOf).join("\n");
    var name = number ? "peel" + number : "slide" + (at.h + 1) + (at.v ? "-" + (at.v + 1) : "") + (whole ? "" : String.fromCharCode(97 + all.indexOf(only)));
    var carried = { from: place[1], name: name, language: language, text: text };
    var first = 1, last = 0; // the lines that are the class's
    if (number) {
      var told = Array.prototype.filter.call(slide.querySelectorAll("p"), function (p) { return !p.closest("aside") && !p.querySelector("a") && p.textContent.trim(); })[0];
      if (told) carried.prompt = told.textContent.trim().replace(/\s+/g, " ").slice(0, 600);
      var lines = ((code.getAttribute("data-line-numbers") || "").split("|")[0].match(/\d+/g) || []).map(Number);
      if (lines.length) { first = Math.min.apply(null, lines); last = Math.max.apply(null, lines); }
    }
    var moved = language === "racket" && !/^\s*#lang\b/.test(text) ? 2 : 0;
    if (moved) carried.text = "#lang racket\n\n" + text;
    if (last) carried.lines = (first + moved) + "-" + (last + moved);
    return carried;
  }
  // What is selected on a slide, to send in its place: in the language of
  // the block it is in, where that is one Peel runs (else Peel's to tell).
  function selected(slide) {
    var selection = window.getSelection();
    var text = String(selection).replace(/[ \t]+$/gm, "").replace(/\s+$/, ""); // a numbered block's empty lines hold a space
    var from = selection.rangeCount && selection.getRangeAt(0).commonAncestorContainer;
    if (!text.trim() || !slide.contains(from)) return null;
    var code = (from.nodeType === 1 ? from : from.parentElement).closest("pre > code");
    return { from: place[1], language: code && languageOf(code), text: text + "\n" };
  }

  var peel = null; // the window Peel is in, once opened from here
  function peelOff(carried) {
    var bytes = new TextEncoder().encode(carried.text);
    var packed = btoa(Array.prototype.map.call(bytes, function (byte) { return String.fromCharCode(byte); }).join("")).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
    var more = ["language", "from", "name", "prompt", "lines"].map(function (key) { return carried[key] ? "&" + key + "=" + encodeURIComponent(carried[key]) : ""; }).join("");
    // a Peel that is open is told by its address alone, and does not load again
    var open = peel && !peel.closed;
    peel = window.open(PEEL + (open ? "/" : ENTER) + "#peel=" + packed + more, "peel");
    if (peel) peel.focus();
  }

  function decorate() {
    Array.prototype.forEach.call(document.querySelectorAll(".reveal .slides section"), function (slide) {
      blocks(slide).forEach(function (code, nth) {
        var pre = code.parentElement;
        if (pre.querySelector(".peel-off")) return;
        var number = blocks(slide).length === 1 && numberOf(slide);
        var button = document.createElement("button");
        button.className = "peel-off";
        button.type = "button";
        button.textContent = number ? "🍊 Peel " + number : "🍊 Peel";
        button.title = blocks(slide).length === 1 ? "Open this code in Peel (E)" : "Open this block in Peel (E: the whole slide's code)";
        button.addEventListener("click", function (event) { event.stopPropagation(); peelOff(snippet(slide, code)); });
        pre.appendChild(button);
      });
    });
  }

  function start() {
    root.classList.add("peel-author");
    decorate();
    Reveal.addKeyBinding({ keyCode: 69, key: "E", description: "Peel this slide's code, or what is selected, off into Peel" }, function () {
      var slide = Reveal.getCurrentSlide();
      var carried = selected(slide) || (blocks(slide).length ? snippet(slide) : null);
      if (carried) peelOff(carried);
    });
  }

  // signed in: the deck list is the author's, and sends anyone else to sign in
  var signedIn = "peel" in root.dataset ? Promise.resolve(true) : fetch("/api/decks", { redirect: "manual" }).then(function (response) { return response.ok; }, function () { return false; });
  signedIn.then(function (yes) { if (yes) (Reveal.isReady() ? start() : Reveal.on("ready", start)); });
})();
