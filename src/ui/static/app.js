// The web UI's script. Every page works without it; it only smooths a few edges.
"use strict";

// A form is sent once. A second press while the first submission is on its way is ignored, so a
// double click on "Sign in" does not count as two attempts.
//
// A form that waits on another service says so while it waits. Its `data-busy` holds the words the
// pressed button shows meanwhile, such as "Searching…"; this script holds no sentence of its own,
// and a form without the attribute only ignores the second press. While such a form is on its way
// it is marked busy for assistive technology, and its buttons are marked as ones that cannot be
// pressed (`aria-disabled`): a button made `disabled` before the browser collects the form's data
// would leave its name and value out of the request. At rest a button is as wide as its own words
// need. At the press its least width and height become the ones it has, set as properties of its
// style, which the content security policy allows from this script, where it refuses a `style`
// attribute; so it never shrinks, and grows by the difference for as long as it waits when its
// waiting words are longer. A row whose controls all stand on the button's line holds that line
// while it waits, and the control beside the button gives way (app.css); a row already on two
// lines keeps its wrapping. A row with a select or a text box beside the button, and a form with
// one in a table's cell, is held at no more than the width its controls take at rest, so that the
// control gives way inside the form and nothing outside it moves. Its own words are kept aside and
// put back.
(function () {
  function buttonsOf(form) {
    return Array.prototype.filter.call(form.elements, function (el) {
      return el.tagName === "BUTTON" && el.type === "submit";
    });
  }

  // Whether `form` lays its controls out in a row, all of them on the line of the box `line`.
  function oneRow(form, line) {
    var style = getComputedStyle(form);
    if (style.display.indexOf("flex") === -1 || style.flexDirection.indexOf("row") !== 0) {
      return false;
    }
    return Array.prototype.every.call(form.children, function (child) {
      var box = child.getBoundingClientRect();
      return (box.width === 0 && box.height === 0) || (box.top < line.bottom && box.bottom > line.top);
    });
  }

  // Whether `form` holds a select or a text box, which can give way to a button that grows.
  function givesWay(form) {
    return Array.prototype.some.call(form.elements, function (el) {
      return el.tagName === "SELECT" || (el.tagName === "INPUT" && ["hidden", "checkbox", "radio", "submit"].indexOf(el.type) === -1);
    });
  }

  // Whether `form` stands in a cell laid out as a table's cell, whose column takes its width from
  // what the form's controls need.
  function inTableCell(form) {
    var cell = form.closest("td, th");
    return !!cell && getComputedStyle(cell).display === "table-cell";
  }

  // The width `form`'s controls take on one line, as they are now.
  function widest(form) {
    form.style.width = "max-content";
    var width = form.getBoundingClientRect().width;
    form.style.removeProperty("width");
    return width;
  }

  // The words of each button that shows its waiting words, kept to be put back.
  var own = new WeakMap();

  function showWaiting(button, words) {
    if (own.has(button)) {
      return;
    }
    var box = button.getBoundingClientRect();
    button.style.minWidth = box.width + "px";
    button.style.minHeight = box.height + "px";
    var form = button.form;
    var row = !!form && oneRow(form, box);
    if (row) {
      form.style.flexWrap = "nowrap";
    }
    // A row with a control beside the button, and such a form in a table's cell, is held at no
    // more than the width its controls take at rest, so that the control gives way inside the form
    // and nothing outside it moves: a table shares its width out by what each cell's content needs.
    if (form && givesWay(form) && (row || inTableCell(form))) {
      form.style.maxWidth = widest(form) + "px";
    }
    own.set(button, Array.prototype.slice.call(button.childNodes));
    button.textContent = words;
  }

  function showOwn(button) {
    var nodes = own.get(button);
    if (!nodes) {
      return;
    }
    button.textContent = "";
    nodes.forEach(function (node) {
      button.appendChild(node);
    });
    button.style.removeProperty("min-width");
    button.style.removeProperty("min-height");
    if (button.form) {
      button.form.style.removeProperty("flex-wrap");
      button.form.style.removeProperty("max-width");
    }
    own.delete(button);
  }

  // A form put back as it was before the press: no busy mark, each button's own words, sizes and
  // marks, and it can be sent again.
  function atRest(form) {
    clearTimeout(timers.get(form));
    timers.delete(form);
    delete form.dataset.sent;
    form.removeAttribute("aria-busy");
    buttonsOf(form).forEach(function (button) {
      button.removeAttribute("aria-disabled");
      showOwn(button);
    });
  }

  // A press whose request the person stops in the browser (Stop, or Esc on a desktop) leaves its
  // form waiting with no page to come. After a minute with no new page a waiting form is put back,
  // so its button reads as at rest and can be pressed again; a page that arrives replaces this one,
  // and its timer with it. The request can still be running when the button goes back, and a
  // second press then sends a second request. A form whose work can rightly take minutes carries
  // `data-busy-long` and keeps waiting, since its button going back to rest while it works would
  // read as a failure; a stopped one of those still needs the page loaded again.
  var GIVE_UP = 60000;
  var timers = new WeakMap();

  document.addEventListener("submit", function (event) {
    var form = event.target;
    if (form.dataset.sent === "yes") {
      event.preventDefault();
      return;
    }
    form.dataset.sent = "yes";
    if (!form.dataset.busy) {
      return;
    }
    form.setAttribute("aria-busy", "true");
    buttonsOf(form).forEach(function (button) {
      button.setAttribute("aria-disabled", "true");
      if (button === event.submitter) {
        showWaiting(button, form.dataset.busy);
      }
    });
    if (!form.hasAttribute("data-busy-long")) {
      // A search made as the person types may have left its own minute running.
      clearTimeout(timers.get(form));
      timers.set(
        form,
        setTimeout(function () {
          atRest(form);
        }, GIVE_UP)
      );
    }
  });

  // A link that waits on another service says so as a form's button does: "More results" on the
  // search page, whose next page waits on TMDB as the Search button does. A link that carries
  // `data-busy` shows those words once it is pressed, keeps the width and height it had, so that
  // nothing on the page moves, is marked busy and as one that cannot be pressed, and a second
  // press goes nowhere. It goes back to rest after the same minute as a form, and when the page
  // comes back from the back-forward cache. A press that opens the link somewhere else, with a
  // key held or another mouse button, leaves this page as it was, and so does one that only moves
  // to a card of the address the page already has, which the browser does not ask for again.
  function linkAtRest(link) {
    clearTimeout(timers.get(link));
    timers.delete(link);
    delete link.dataset.sent;
    link.removeAttribute("aria-busy");
    link.removeAttribute("aria-disabled");
    showOwn(link);
  }

  document.addEventListener("click", function (event) {
    var link = event.target.closest && event.target.closest("a[data-busy]");
    if (!link) {
      return;
    }
    // A press that opens the link elsewhere is the browser's, whether the link waits or not.
    if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) {
      return;
    }
    if (link.dataset.sent === "yes") {
      event.preventDefault();
      return;
    }
    if (event.defaultPrevented) {
      return;
    }
    // A link to a card of this very address only moves within the page, and waits on nothing.
    if (link.hash && link.href.split("#")[0] === location.href.split("#")[0]) {
      return;
    }
    link.dataset.sent = "yes";
    link.setAttribute("aria-busy", "true");
    link.setAttribute("aria-disabled", "true");
    showWaiting(link, link.dataset.busy);
    timers.set(
      link,
      setTimeout(function () {
        linkAtRest(link);
      }, GIVE_UP)
    );
  });

  // A page the browser brings back from its back-forward cache has its forms and links as they
  // were before the press, and can be sent again. The `pageshow` of a page's own first load
  // changes nothing, so a press made before it goes on waiting.
  window.addEventListener("pageshow", function (event) {
    if (!event.persisted) {
      return;
    }
    document.querySelectorAll("form[data-sent]").forEach(atRest);
    document.querySelectorAll("a[data-sent]").forEach(linkAtRest);
  });

  // Safari on an iPhone has shown a button's pressed state (`:active`) only on a page that listens
  // for touches; the browser suite cannot check that.
  document.addEventListener("touchstart", function () {}, { passive: true });

  // Search as the person types (begins).
  // A search that searches as the person types: the Search page's and a change's search for the
  // right title. Its form carries `data-live`, the id of the region that holds the page's results,
  // which the page draws on every load, with an empty line beside it that announces (`aria-live`),
  // whose id is the region's with `-said`. Once the box has not changed for SEARCH_AFTER
  // milliseconds and holds at least LEAST characters, its spaces trimmed, the script asks for the
  // address a press of Search would load, with the form's other fields, and puts the answer's
  // region in place of the page's own; the heading, the form and the box, what was typed and where
  // the cursor is, stay as they are. Words equal to those whose results are shown, or to those on
  // their way, ask nothing. The address becomes the one asked for, with no new history entry, so a
  // reload or a Back to the page shows the same results, and a notice of an earlier list change
  // under the heading goes with the old results. An empty box empties the region and takes the
  // query out of the address. While a request is on its way the Search button waits as a press
  // makes it wait, and the form is busy; the button can still be pressed, and a press or Enter
  // sends the form as ever and stops the search on its way. A change of the box stops one on its
  // way for other words, and a newer search stops an older one, so an answer for words no longer
  // in the box is never drawn. A request that fails (no answer, a redirect, a status other than
  // 200, an answer that is not HTML or has no such region) leaves the results as they were and the
  // button at rest. The answer is the service's own page, and only its results region is taken in;
  // this is the one place the script reads markup. Nothing is asked while an input method composes
  // words, only once it ends. Once an answer is drawn, the line that announces takes the region's
  // `data-said`, the sentence the page drew for a screen reader, and nothing else is said.
  var SEARCH_AFTER = 400;
  var LEAST = 2;
  // The line is emptied first and given the sentence a moment later, so that the same sentence
  // twice in a row is announced twice.
  var SAY_AFTER = 100;
  var searches = new WeakMap();
  var saying = null;

  function boxOf(form) {
    return form.querySelector('input[type="search"]');
  }

  function wordsOf(form) {
    return boxOf(form).value.trim();
  }

  // What the script knows of `form`'s search: the words whose results the page shows, the words
  // on their way and their request, the turn that only the newest request holds, the timer of the
  // search to come, and whether an input method is composing.
  function searchOf(form) {
    var search = searches.get(form);
    if (!search) {
      search = { shown: boxOf(form).defaultValue.trim(), asked: null, request: null, turn: 0, timer: null, composing: false };
      searches.set(form, search);
    }
    return search;
  }

  // The address of the search for `words`, or of the form with no query when there are none: the
  // form's own address and fields, as a press sends them, with the words trimmed.
  function addressOf(form, words) {
    var fields = new URLSearchParams(new FormData(form));
    var name = boxOf(form).name;
    if (words) {
      fields.set(name, words);
    } else {
      fields.delete(name);
    }
    var address = new URL(form.getAttribute("action"), location.href);
    address.search = fields.toString();
    return address.href;
  }

  // Stop the request on its way, so that its answer is never drawn and leaves the form alone.
  function stopRequest(search) {
    search.turn += 1;
    if (search.request) {
      search.request.abort();
      search.request = null;
    }
    search.asked = null;
  }

  // Take away the notice of a list change under the page's heading, which stands beside the form.
  function dropNotices(form) {
    Array.prototype.slice.call(form.parentNode.children).forEach(function (el) {
      if (el.classList.contains("notice")) {
        el.remove();
      }
    });
  }

  function announce(form, sentence) {
    var line = document.getElementById(form.dataset.live + "-said");
    clearTimeout(saying);
    if (!line) {
      return;
    }
    line.textContent = "";
    if (sentence) {
      saying = setTimeout(function () {
        line.textContent = sentence;
      }, SAY_AFTER);
    }
  }

  function draw(form, search, region, words, address) {
    var old = document.getElementById(form.dataset.live);
    if (!old) {
      return;
    }
    // Focus in the old results would fall to the page's start with them; it goes back to the box.
    var focused = old.contains(document.activeElement);
    old.replaceWith(region);
    if (focused) {
      var box = boxOf(form);
      box.focus();
      box.setSelectionRange(box.value.length, box.value.length);
    }
    dropNotices(form);
    search.shown = words;
    history.replaceState(history.state, "", address);
    announce(form, region.getAttribute("data-said") || "");
    // The title list's views, and a poster that fails, are set up in the region as on a load.
    region.dispatchEvent(new CustomEvent("dmm:drawn", { bubbles: true }));
  }

  function empty(form, search) {
    var region = document.getElementById(form.dataset.live);
    if (region) {
      region.textContent = "";
      region.removeAttribute("data-said");
    }
    dropNotices(form);
    search.shown = "";
    history.replaceState(history.state, "", addressOf(form, ""));
    announce(form, "");
  }

  function searchNow(form) {
    var search = searchOf(form);
    search.timer = null;
    if (form.dataset.sent === "yes" || search.composing) {
      return;
    }
    var words = wordsOf(form);
    if (words === search.asked || words === search.shown) {
      return;
    }
    if (!words) {
      empty(form, search);
      return;
    }
    if (Array.from(words).length < LEAST) {
      return;
    }
    var address = addressOf(form, words);
    // Only the service itself is asked.
    if (new URL(address).origin !== location.origin) {
      return;
    }
    stopRequest(search);
    var turn = search.turn;
    var request = new AbortController();
    search.request = request;
    search.asked = words;
    form.setAttribute("aria-busy", "true");
    if (form.dataset.busy) {
      buttonsOf(form).forEach(function (button) {
        showWaiting(button, form.dataset.busy);
      });
    }
    // A search waits a minute at most, as a press does; then it is stopped and the form is at rest.
    timers.set(
      form,
      setTimeout(function () {
        if (turn === search.turn) {
          stopRequest(search);
          atRest(form);
        }
      }, GIVE_UP)
    );
    // A session that has ended redirects to sign-in; that is a failure here, not an answer.
    fetch(address, { credentials: "same-origin", redirect: "error", signal: request.signal })
      .then(function (response) {
        var type = response.headers.get("Content-Type") || "";
        return response.status === 200 && /^text\/html(;|$)/i.test(type) ? response.text() : "";
      })
      .then(function (page) {
        if (turn !== search.turn || !page) {
          return;
        }
        // The service's own page, read for its results region alone.
        var region = new DOMParser().parseFromString(page, "text/html").getElementById(form.dataset.live);
        if (region) {
          draw(form, search, document.adoptNode(region), words, address);
        }
      })
      .catch(function () {})
      .then(function () {
        if (turn !== search.turn) {
          return;
        }
        search.request = null;
        search.asked = null;
        atRest(form);
      });
  }

  // A change of `form`'s box: a request on its way for other words is stopped, and the search
  // waits for the person to stop typing, or for an input method to end its words.
  function changed(form) {
    var search = searchOf(form);
    clearTimeout(search.timer);
    search.timer = null;
    if (form.dataset.sent === "yes") {
      return;
    }
    if (search.request && search.asked !== wordsOf(form)) {
      stopRequest(search);
      atRest(form);
    }
    if (search.composing) {
      return;
    }
    search.timer = setTimeout(function () {
      searchNow(form);
    }, SEARCH_AFTER);
  }

  // The form whose box an event happened in, when that form searches as the person types.
  function liveForm(event) {
    var box = event.target;
    if (!box || box.tagName !== "INPUT" || box.type !== "search" || !box.form || !box.form.dataset.live) {
      return null;
    }
    return box.form;
  }

  document.addEventListener("input", function (event) {
    var form = liveForm(event);
    if (form) {
      changed(form);
    }
  });

  ["compositionstart", "compositionend"].forEach(function (type) {
    document.addEventListener(type, function (event) {
      var form = liveForm(event);
      if (form) {
        searchOf(form).composing = type === "compositionstart";
        changed(form);
      }
    });
  });

  // Another page on its way: every search to come and on its way is stopped, so that no answer is
  // drawn, nor the address replaced, while the next page loads. A search form that was waiting is
  // put at rest, but for `sent`, the form being sent, whose waiting look stays the press's.
  function stopEvery(sent) {
    document.querySelectorAll("form[data-live]").forEach(function (form) {
      var search = searches.get(form);
      if (!search) {
        return;
      }
      clearTimeout(search.timer);
      search.timer = null;
      var waiting = !!search.request;
      stopRequest(search);
      if (waiting && form !== sent) {
        atRest(form);
      }
    });
  }

  // A press of Search, or Enter, sends the form as ever, and so does any other form's press.
  document.addEventListener("submit", function (event) {
    stopEvery(event.target);
  });

  // A link followed in this tab: a press with the main button and no key held, on a link that
  // neither opens elsewhere nor only moves within the page.
  document.addEventListener(
    "click",
    function (event) {
      var link = event.target.closest && event.target.closest("a[href]");
      if (!link || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) {
        return;
      }
      if ((link.target && link.target !== "_self") || link.hasAttribute("download")) {
        return;
      }
      if (link.hash && link.href.split("#")[0] === location.href.split("#")[0]) {
        return;
      }
      stopEvery(null);
    },
    true
  );

  // Words in the box that its results do not show, as when a browser puts typed words back on a
  // reload or a Back, are searched as if they were typed.
  function searchWhatIsTyped() {
    document.querySelectorAll("form[data-live]").forEach(function (form) {
      if (wordsOf(form) !== searchOf(form).shown) {
        changed(form);
      }
    });
  }

  document.addEventListener("DOMContentLoaded", searchWhatIsTyped);

  // A page the browser brings back from its back-forward cache has its search forms at rest, with
  // nothing on its way, and then searches what its boxes hold.
  window.addEventListener("pageshow", function (event) {
    if (!event.persisted) {
      return;
    }
    document.querySelectorAll("form[data-live]").forEach(function (form) {
      var search = searches.get(form);
      if (search) {
        clearTimeout(search.timer);
        search.timer = null;
        search.composing = false;
        stopRequest(search);
      }
      atRest(form);
    });
    searchWhatIsTyped();
  });

  // Search waits often on these forms, so the script gives it at rest a least width of what its
  // waiting words need (app.css, `--waiting-width`), and the box beside it the basis it has while
  // the search waits (`--box-basis`): nothing moves while it waits, typed or pressed. Without the
  // script Search is as wide as its own words.
  function holdRoom() {
    document.querySelectorAll("form[data-live]").forEach(function (form) {
      if (!form.dataset.busy) {
        return;
      }
      form.style.setProperty("--box-basis", "0px");
      buttonsOf(form).forEach(function (button) {
        var nodes = Array.prototype.slice.call(button.childNodes);
        button.textContent = form.dataset.busy;
        var width = button.getBoundingClientRect().width;
        button.textContent = "";
        nodes.forEach(function (node) {
          button.appendChild(node);
        });
        button.style.setProperty("--waiting-width", width + "px");
      });
    });
  }

  // The width is measured once the page's stylesheets apply: WebKit can run this script before
  // they have loaded, when the button has the browser's own padding. A stylesheet that fails to
  // load leaves Search as wide as its own words.
  var unstyled = Array.prototype.filter.call(document.querySelectorAll('link[rel="stylesheet"]'), function (link) {
    return !link.sheet;
  });
  var loading = unstyled.length;
  if (!loading) {
    holdRoom();
  }
  unstyled.forEach(function (link) {
    link.addEventListener("load", function () {
      loading -= 1;
      if (!loading) {
        holdRoom();
      }
    });
  });
  // Search as the person types (ends).
})();

// The title list has a grid view and a rows view. The choice is kept in this browser and applies
// to every page that has the list. Storage can be refused (a private window, blocked site data),
// so every access is guarded and the grid is the default.
(function () {
  var KEY = "dmm-view";

  function stored() {
    try {
      var value = window.localStorage.getItem(KEY);
      return value === "rows" ? "rows" : "grid";
    } catch (e) {
      return "grid";
    }
  }

  function remember(view) {
    try {
      window.localStorage.setItem(KEY, view);
    } catch (e) {
      // The choice then lasts only until the page is left.
    }
  }

  function show(view) {
    document.querySelectorAll(".titles").forEach(function (list) {
      list.classList.toggle("grid", view === "grid");
      list.classList.toggle("rows", view === "rows");
    });
    document.querySelectorAll(".view-switch button").forEach(function (button) {
      button.setAttribute("aria-pressed", button.dataset.view === view ? "true" : "false");
    });
  }

  // A poster that does not load leaves a plain block with the title.
  function missing(image) {
    var poster = image.closest(".poster");
    if (poster) {
      poster.classList.add("noposter");
    }
  }

  document.addEventListener("click", function (event) {
    var button = event.target.closest && event.target.closest(".view-switch button");
    if (!button) {
      return;
    }
    var view = button.dataset.view === "rows" ? "rows" : "grid";
    remember(view);
    show(view);
  });

  // An image's error event does not bubble, so it is caught on the way down.
  document.addEventListener(
    "error",
    function (event) {
      if (event.target && event.target.tagName === "IMG") {
        missing(event.target);
      }
    },
    true
  );

  // A title's page asks what is available for a title the library does not hold. The answer is
  // one element holding one sentence, and only that sentence goes into the page, as text. While
  // the request runs, the line shows the words of its `data-checking` in place of the link that
  // checks without the script, and is busy, so that a screen reader announces it once, when the
  // answer is in (the line is `aria-live`). When the answer cannot be loaded, the link comes back,
  // with the words of the line's `data-failed` before it, in the colour of a failure to read
  // another service, so that the person knows the check failed and that the link tries again.
  var OPEN = '<p class="availability">';
  var CLOSE = "</p>";

  function sentenceOf(fragment) {
    if (fragment.indexOf(OPEN) !== 0 || fragment.slice(-CLOSE.length) !== CLOSE) {
      return "";
    }
    return fragment.slice(OPEN.length, -CLOSE.length);
  }

  function loadAvailability(box) {
    var line = box.querySelector(".availability");
    if (!line || !window.fetch) {
      return;
    }
    var link = Array.prototype.slice.call(line.childNodes);
    function putBack() {
      line.textContent = "";
      if (line.dataset.failed) {
        var failed = document.createElement("span");
        failed.className = "problem";
        failed.textContent = line.dataset.failed;
        line.appendChild(failed);
        line.appendChild(document.createTextNode(" "));
      }
      link.forEach(function (node) {
        line.appendChild(node);
      });
    }
    line.setAttribute("aria-busy", "true");
    if (line.dataset.checking) {
      line.textContent = line.dataset.checking;
    }
    // A session that has ended redirects to sign-in; that is a failure here, not an answer.
    fetch(box.dataset.availability, { credentials: "same-origin", redirect: "error" })
      .then(function (response) {
        return response.ok ? response.text() : "";
      })
      .then(function (fragment) {
        var text = sentenceOf(fragment.trim());
        if (text) {
          line.textContent = text;
        } else {
          putBack();
        }
      })
      .catch(putBack)
      .then(function () {
        line.removeAttribute("aria-busy");
      });
  }

  // What `root` needs once it is in the page: the whole document when it loads, and a search's
  // results region the script draws in place of the page's own (`dmm:drawn`).
  function ready(root) {
    root.querySelectorAll("[data-availability]").forEach(loadAvailability);
    // The buttons are in the page hidden, since they do nothing without this script.
    root.querySelectorAll(".view-switch").forEach(function (group) {
      group.hidden = false;
    });
    show(stored());
    // An image that failed before this script ran: complete, with a source, and no width. A lazy
    // image the page has not asked for yet is not complete in Chromium, Firefox or WebKit, so it is
    // never taken for one that failed; Chromium and Firefox give it no current source, WebKit one.
    root.querySelectorAll(".poster img").forEach(function (image) {
      if (image.complete && image.currentSrc && image.naturalWidth === 0) {
        missing(image);
      }
    });
  }

  document.addEventListener("DOMContentLoaded", function () {
    ready(document);
  });

  document.addEventListener("dmm:drawn", function (event) {
    ready(event.target);
  });
})();
