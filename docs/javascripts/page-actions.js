// Copy the source Markdown and report the result without interrupting the reader.
const copyPage = document.querySelector("[data-copy-page]");

if (copyPage && navigator.clipboard && navigator.clipboard.writeText) {
  const label = copyPage.querySelector("span");
  const status = document.querySelector(".page-action-status");
  let resetLabel;

  copyPage.addEventListener("click", async () => {
    if (copyPage.getAttribute("aria-busy") === "true") return;

    clearTimeout(resetLabel);
    copyPage.setAttribute("aria-busy", "true");
    label.textContent = "Copying…";
    status.textContent = "";

    try {
      const response = await fetch(copyPage.dataset.copyPage);
      if (!response.ok) throw new Error("Markdown is unavailable");
      await navigator.clipboard.writeText(await response.text());
      label.textContent = "Copied";
      status.textContent = "Page Markdown copied to the clipboard.";
    } catch {
      label.textContent = "Copy failed";
      status.textContent = "Could not copy the page. Use View as Markdown to open the source.";
    } finally {
      copyPage.removeAttribute("aria-busy");
      resetLabel = setTimeout(() => { label.textContent = "Copy page"; }, 2500);
    }
  });
  copyPage.hidden = false;
}
