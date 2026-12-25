// The pages work without this; it only makes them easier to use.
"use strict";

// What cannot be taken back is asked about first.
document.addEventListener("click", (event) => {
  const question = event.target.dataset && event.target.dataset.confirm;
  if (question && !window.confirm(question)) event.preventDefault();
});

// One box ticks all of its table.
document.addEventListener("change", (event) => {
  const box = event.target;
  if (box.dataset && box.dataset.all !== undefined) {
    const boxes = box.closest("table").querySelectorAll("input[type=checkbox]");
    boxes.forEach((each) => (each.checked = box.checked));
  }
  // A chosen file goes into the field it is meant for.
  if (box.dataset && box.dataset.into && box.files.length) {
    const into = document.getElementById(box.dataset.into);
    box.files[0].text().then((text) => (into.value = text));
  }
});

// A field a link leads to may be in a folded group.
const target = document.getElementById(location.hash.slice(1));
for (let folded = target; folded; folded = folded.parentElement) {
  if (folded.tagName === "DETAILS") folded.open = true;
}
if (target) target.scrollIntoView({ block: "center" });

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
