phoenix.messages.onSend(text => {
  const next = text.replace(/(https?:\/\/)(?:canary|ptb)\.(discord\.com\/channels\/)/g, "$1$2");
  return next === text ? undefined : next;
});
