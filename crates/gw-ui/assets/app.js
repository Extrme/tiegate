// The pages work without this; it only makes them easier to use.
"use strict";

// What cannot be taken back is asked about first.
document.addEventListener("click", (event) => {
  const question = event.target.dataset && event.target.dataset.confirm;
  if (question && !window.confirm(question)) event.preventDefault();
});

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
