const review = phoenix.ui.reviewPluginChanges;
if (!review) throw new Error("Plugin review needs the Suncord desktop modal API.");
void phoenix.sleep(1500).then(review);
