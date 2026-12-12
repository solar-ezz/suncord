function unindent(text: string): string {
  // Users cannot send tabs, they get converted to spaces. A pasted tab is turned into four spaces first.
  const spaced = text.replace(/\t/g, "    ");
  const indents = spaced.match(/^ *(?=\S)/gm);
  const min = indents?.reduce((least, indent) => Math.min(least, indent.length), Infinity) ?? 0;
  if (!min || !Number.isFinite(min)) return spaced;
  return spaced.replace(new RegExp(`^ {${min}}`, "gm"), "");
}

phoenix.messages.onSend(text => {
  const next = text.replace(/```(.|\n)*?```/g, block => {
    const lines = block.split("\n");
    if (lines.length < 2) return block; // Inline code is left alone.
    let suffix = "";
    if (lines[lines.length - 1] === "```") suffix = lines.pop() ?? "";
    return `${lines[0]}\n${unindent(lines.slice(1).join("\n"))}\n${suffix}`;
  });
  return next === text ? undefined : next;
});
