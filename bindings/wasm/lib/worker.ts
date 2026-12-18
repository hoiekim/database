// The worker a page's `open` makes (`browser.ts`): it serves the page that
// made it, from its own scope. Its imports are this package's own files
// alone, so that a page can load it without a bundler.

import { type Port, serve } from "./serve.js";

serve(globalThis as unknown as Port);
