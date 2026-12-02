// Adds a link back to the landing page in the book's top bar.
(function () {
	var bar = document.querySelector(".left-buttons");
	if (!bar) return;
	var home = document.createElement("a");
	home.href = "../";
	home.className = "clerk-home";
	home.textContent = "← Le Clerk";
	bar.appendChild(home);
})();
