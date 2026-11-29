// The web UI's script. Every page works without it; it only smooths a few edges.
"use strict";

// A form is sent once. A second click while the first submission is on its way is ignored, so a
// double click on "Sign in" does not count as two attempts.
document.addEventListener("submit", function (event) {
  var form = event.target;
  if (form.dataset.sent === "yes") {
    event.preventDefault();
    return;
  }
  form.dataset.sent = "yes";
});

// A page the browser restores from its back-forward cache can be sent again.
window.addEventListener("pageshow", function () {
  document.querySelectorAll("form[data-sent]").forEach(function (form) {
    delete form.dataset.sent;
  });
});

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
  // one element holding one sentence, and only that sentence goes into the page, as text. When it
  // cannot be loaded, the link that checks without the script stays.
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
    // A session that has ended redirects to sign-in; that is a failure here, not an answer.
    fetch(box.dataset.availability, { credentials: "same-origin", redirect: "error" })
      .then(function (response) {
        return response.ok ? response.text() : "";
      })
      .then(function (fragment) {
        var text = sentenceOf(fragment.trim());
        if (text) {
          line.textContent = text;
        }
      })
      .catch(function () {
        // The link stays.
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
