const platforms = [
  { value: "desktop", label: "Desktop" },
  { value: "web", label: "Web" },
  { value: "android", label: "Android" },
  { value: "ios", label: "iOS" },
  { value: "xbox", label: "Xbox" },
  { value: "playstation", label: "PlayStation" },
  { value: "vr", label: "VR" },
] as const;

const settings = phoenix.settings.define({
  platform: {
    type: "select",
    title: "Presence platform",
    description: "Applies the next time Phoenix connects with a new session.",
    options: platforms,
    default: "desktop",
    onChange(value) {
      const platform = platforms.find(platform => platform.value === value);
      if (platform) phoenix.setPresencePlatform?.(platform.value);
    },
  },
});

phoenix.setPresencePlatform?.(settings.platform);
