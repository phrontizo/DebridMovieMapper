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
