// Sign in from a console link that carries the token (#token=..., as the TV
// app's QR code does) or a one-time pairing code (#code=..., as seedpipe serve
// and seedpipe pair print) in its fragment. The fragment never reaches the
// server; drop it from the address bar and history before anything else.
(() => {
  const signIn = () => {
    const match = /^#(token|code)=([^&]+)/.exec(location.hash);
    if (!match) return;
    history.replaceState(null, "", location.pathname + location.search);
    const [field, action] =
      match[1] === "token" ? ["token", "/ui/session"] : ["code", "/ui/pair"];
    const form = document.querySelector(`form[action="${action}"]`);
    if (!form) return;
    form.elements.namedItem(field).value = decodeURIComponent(match[2]);
    form.submit();
  };
  signIn();
  addEventListener("hashchange", signIn);
})();

// This script is shared by the sign-in page and the console.
(() => {
  const menu = document.getElementById("language-menu");
  if (!menu) return;
  document.addEventListener("click", (event) => {
    if (menu.open && !menu.contains(event.target)) menu.open = false;
  });
  menu.addEventListener("keydown", (event) => {
    if (menu.open && event.key === "Escape") {
      menu.open = false;
      menu.querySelector("summary").focus();
    }
  });
})();
