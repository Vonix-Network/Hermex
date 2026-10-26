/* Zion site — behaviour only. No framework, no build step. */
(function () {
  "use strict";

  /* ---------------------------------------------------------------- drawer */
  var drawer = document.getElementById("drawer");
  var openBtn = document.getElementById("navopen");

  function openDrawer() {
    if (!drawer) return;
    drawer.setAttribute("open", "");
    if (openBtn) openBtn.setAttribute("aria-expanded", "true");
    var first = drawer.querySelector("a, button");
    if (first) first.focus();
    document.body.style.overflow = "hidden";
  }

  function closeDrawer() {
    if (!drawer) return;
    drawer.removeAttribute("open");
    if (openBtn) {
      openBtn.setAttribute("aria-expanded", "false");
      openBtn.focus();
    }
    document.body.style.overflow = "";
  }

  if (openBtn) openBtn.addEventListener("click", openDrawer);
  ["drawerclose", "drawerx"].forEach(function (id) {
    var el = document.getElementById(id);
    if (el) el.addEventListener("click", closeDrawer);
  });
  if (drawer) {
    drawer.querySelectorAll("a[href^='#']").forEach(function (a) {
      a.addEventListener("click", closeDrawer);
    });
    drawer.addEventListener("keydown", function (e) {
      if (e.key === "Escape") closeDrawer();
      if (e.key !== "Tab") return;
      var items = drawer.querySelectorAll("a[href], button:not([tabindex='-1'])");
      if (!items.length) return;
      var first = items[0];
      var last = items[items.length - 1];
      if (e.shiftKey && document.activeElement === first) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && document.activeElement === last) {
        e.preventDefault();
        first.focus();
      }
    });
  }

  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape" && drawer && drawer.hasAttribute("open")) closeDrawer();
  });

  /* ------------------------------------------------------- copy buttons */
  document.querySelectorAll("[data-copy]").forEach(function (btn) {
    btn.addEventListener("click", function () {
      var target = document.getElementById(btn.getAttribute("data-copy"));
      if (!target) return;
      var text = target.innerText;
      var done = function () {
        var prev = btn.textContent;
        btn.textContent = "Copied";
        setTimeout(function () { btn.textContent = prev; }, 1400);
      };
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done, function () {});
      } else {
        var ta = document.createElement("textarea");
        ta.value = text;
        ta.setAttribute("readonly", "");
        ta.style.position = "fixed";
        ta.style.left = "-9999px";
        document.body.appendChild(ta);
        ta.select();
        try { document.execCommand("copy"); done(); } catch (err) { /* noop */ }
        document.body.removeChild(ta);
      }
    });
  });

  /* ------------------------------------------------------- active section */
  var links = Array.prototype.slice.call(
    document.querySelectorAll(".masthead nav a[href^='#']")
  );
  var byId = {};
  links.forEach(function (a) {
    byId[a.getAttribute("href").slice(1)] = a;
  });

  var targets = Object.keys(byId)
    .map(function (id) { return document.getElementById(id); })
    .filter(Boolean);

  if ("IntersectionObserver" in window && targets.length) {
    var visible = new Set();
    var io = new IntersectionObserver(
      function (entries) {
        entries.forEach(function (entry) {
          if (entry.isIntersecting) visible.add(entry.target.id);
          else visible.delete(entry.target.id);
        });
        var current = null;
        for (var i = 0; i < targets.length; i++) {
          if (visible.has(targets[i].id)) { current = targets[i].id; break; }
        }
        links.forEach(function (a) { a.removeAttribute("aria-current"); });
        if (current && byId[current]) byId[current].setAttribute("aria-current", "true");
      },
      { rootMargin: "-72px 0px -55% 0px", threshold: 0 }
    );
    targets.forEach(function (t) { io.observe(t); });
  }
})();
