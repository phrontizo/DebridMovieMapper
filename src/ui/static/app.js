// The web UI's script. Every page works without it; it only smooths a few edges.
"use strict";

// A form is sent once. A second press while the first submission is on its way is ignored, so a
// double click on "Sign in" does not count as two attempts.
//
// A form that waits on another service says so while it waits. Its `data-busy` holds the words the
// pressed button shows meanwhile, such as "Linking…"; this script holds no sentence of its own, and
// a form without the attribute only ignores the second press. While such a form is on its way it is
// marked busy for assistive technology, and its buttons are marked as ones that cannot be pressed
// (`aria-disabled`): a button made `disabled` before the browser collects the form's data would
// leave its name and value out of the request. Each of its buttons holds those words from the
// start, hidden, in the same place as its own (`.waits` in app.css), so that it is as wide and as
// high whichever it shows, and nothing beside it moves.
(function () {
  function buttonsOf(form) {
    return Array.prototype.filter.call(form.elements, function (el) {
      return el.tagName === "BUTTON" && el.type === "submit";
    });
  }

  // Give `button` its own words and `words`, one over the other, the second hidden.
  function makeRoom(button, words) {
    if (button.querySelector(".waits")) {
      return;
    }
    var own = document.createElement("span");
    while (button.firstChild) {
      own.appendChild(button.firstChild);
    }
    var waiting = document.createElement("span");
    waiting.textContent = words;
    waiting.setAttribute("aria-hidden", "true");
    var both = document.createElement("span");
    both.className = "waits";
    both.appendChild(own);
    both.appendChild(waiting);
    button.appendChild(both);
  }

  // Show `button`'s words for waiting, or its own; the other stays in place, hidden.
  function showWords(button, waiting) {
    var both = button.querySelector(".waits");
    if (!both) {
      return;
    }
    var shown = waiting ? both.lastElementChild : both.firstElementChild;
    var hidden = waiting ? both.firstElementChild : both.lastElementChild;
    shown.removeAttribute("aria-hidden");
    hidden.setAttribute("aria-hidden", "true");
  }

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
        showWords(button, true);
      }
    });
  });

  // A page the browser restores from its back-forward cache has its buttons as they were before
  // the press, and can be sent again.
  window.addEventListener("pageshow", function () {
    document.querySelectorAll("form[data-sent]").forEach(function (form) {
      delete form.dataset.sent;
      form.removeAttribute("aria-busy");
      buttonsOf(form).forEach(function (button) {
        button.removeAttribute("aria-disabled");
        showWords(button, false);
      });
    });
  });

  document.addEventListener("DOMContentLoaded", function () {
    document.querySelectorAll("form[data-busy]").forEach(function (form) {
      buttonsOf(form).forEach(function (button) {
        makeRoom(button, form.dataset.busy);
      });
    });
  });

  // Safari on an iPhone shows a button's pressed state (`:active`) only on a page that listens
  // for touches.
  document.addEventListener("touchstart", function () {}, { passive: true });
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
  // answer is in (the line is `aria-live`). When the answer cannot be loaded, the link comes back.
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

  document.addEventListener("DOMContentLoaded", function () {
    document.querySelectorAll("[data-availability]").forEach(loadAvailability);
    // The buttons are in the page hidden, since they do nothing without this script.
    document.querySelectorAll(".view-switch").forEach(function (group) {
      group.hidden = false;
    });
    show(stored());
    // An image that failed before this script ran. A lazy image that has not started loading is
    // complete with no width too, but has no current source yet.
    document.querySelectorAll(".poster img").forEach(function (image) {
      if (image.complete && image.currentSrc && image.naturalWidth === 0) {
        missing(image);
      }
    });
  });
})();
