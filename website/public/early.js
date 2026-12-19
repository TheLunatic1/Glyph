// Runs before the first paint, so the page does not move when the other scripts arrive.
document.documentElement.classList.add("js");
if (/Android|iPhone|iPad|Mobile/i.test(navigator.userAgent) || (/Mac/.test(navigator.userAgent) && navigator.maxTouchPoints > 1)) {
  document.documentElement.classList.add("phone");
}
