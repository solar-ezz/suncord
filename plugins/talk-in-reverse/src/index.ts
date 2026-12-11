let reverse = false;

const toggle = phoenix.ui.addComposerButton({
  icon: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M3 8h17m-4-4 4 4-4 4M21 16H4m4-4-4 4 4 4" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>',
  label: "Enable Reverse Message",
  onPress() {
    reverse = !reverse;
    toggle.update({
      label: reverse ? "Disable Reverse Message" : "Enable Reverse Message",
      tint: reverse ? 0xff23a55a : null,
    });
  },
});

phoenix.messages.onSend(text => {
  if (reverse) return Array.from(text).reverse().join("");
});
