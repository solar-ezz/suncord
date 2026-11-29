export default {
   description: "Adds a button under Home in the server list that marks every server as read (Desktop)",
   version: "1.0.0",
   author: "acasamit",
   // Reading what is unread and marking it read go through the client's own
   // commands, in `phoenix.discord`.
   permissions: ["discord"],
} satisfies Phoenix.Manifest;
