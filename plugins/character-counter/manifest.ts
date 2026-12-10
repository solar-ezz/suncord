export default {
   description: "Adds a character counter to the message box",
   version: "1.0.0",
   author: "thororen, creations",
   // Desktop has no composer text to count, so it stays off there.
   platform: "mobile",
   permissions: ["discord", "hooks"],
} satisfies Phoenix.Manifest;
