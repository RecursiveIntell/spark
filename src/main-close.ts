// Leave the editor visible if saving fails or a recording/quit starts
// while the write is in flight. Closing a window is not a request to quit.
export function createHideOnClose(editor: {
  blocked: () => boolean;
  saved: () => Promise<boolean>;
  hide: () => Promise<void>;
}) {
  let hiding = false;
  return async () => {
    if (hiding || editor.blocked()) return;
    hiding = true;
    try {
      if (!await editor.saved()) throw new Error("Your idea has unsaved changes. Save it and try again.");
      if (!editor.blocked()) await editor.hide();
    } finally {
      hiding = false;
    }
  };
}
