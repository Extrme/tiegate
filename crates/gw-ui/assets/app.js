// The pages work without this; it only makes them easier to use.
"use strict";

// A form that takes a while says so, and is not sent twice.
document.addEventListener("submit", (event) => {
  const form = event.target;
  if (!form.dataset.busy) return;
  const note = document.createElement("p");
  note.className = "busy";
  note.textContent = form.dataset.busy;
  form.append(note);
  form.querySelectorAll("button").forEach((button) => (button.disabled = true));
});
