// Safari runs this in the page the person chose "Open in Express" on: `run` before
// ActionHandler.swift, `finalize` with its answer.
var ExtensionPreprocessingJS = {
  run: function (args) {
    args.completionFunction({ url: document.URL });
  },
  finalize: function (answer) {
    if (answer.page) {
      window.location.href = answer.page;
    } else {
      window.alert(answer.message);
    }
  },
};
