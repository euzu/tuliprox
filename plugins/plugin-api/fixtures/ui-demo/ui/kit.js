// UI kit showcase of the menu page. Loaded after _sdk/ui.js.
(async () => {
  const $ = (id) => document.getElementById(id);
  await window.tuliprox.ready;

  window.tuliproxUi.registerIcon("Ball", { path: "M2 12a10 10 0 1 0 20 0 10 10 0 0 0-20 0Z" });

  const propSelect = $("kit-select-prop");
  propSelect.options = [
    { value: "one", label: "Eintrag eins" },
    { value: "xss", label: "<img src=x onerror=alert(1)> per Eigenschaft" },
    "Eintrag drei"
  ];
  propSelect.value = "one";

  const dialog = $("kit-dialog");
  $("kit-dialog-open").addEventListener("click", () => dialog.showModal());
  $("kit-dialog-close").addEventListener("click", () => dialog.close());

  $("kit-tabs").addEventListener("tabchange", (event) => {
    $("kit-tabs-out").textContent = "tab: " + event.detail.id;
  });

  // The sandbox of the frame blocks form submits, so the button reads the form.
  $("kit-form-submit").addEventListener("click", () => {
    const form = $("kit-form");
    if (!form.reportValidity()) return;
    const entries = [];
    new FormData(form).forEach((value, key) => entries.push(key + "=" + value));
    $("kit-form-out").textContent = entries.join(", ");
  });
})();
