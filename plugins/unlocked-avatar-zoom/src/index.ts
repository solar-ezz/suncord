const setLimit = phoenix.ui.setAvatarCropZoomLimit;
if (!setLimit) throw new Error("Avatar crop zoom is unavailable on this Phoenix build.");

function updateLimit(value: string) {
  if (!setLimit?.(Number(value))) throw new Error("Invalid avatar crop zoom limit.");
}

const settings = phoenix.settings.define({
  zoomMultiplier: {
    type: "select",
    title: "Maximum zoom",
    description: "Applies the next time you open the crop tool.",
    options: Array.from({ length: 15 }, (_, index) => ({
      value: String(index + 2),
      label: `${index + 2}×`,
    })),
    default: "4",
    onChange: updateLimit,
  },
});

updateLimit(settings.zoomMultiplier);
