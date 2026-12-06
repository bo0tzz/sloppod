// Mermaid, in the hidden frame `markdown.svelte.ts` makes for it: Mermaid draws into its document while it renders,
// before anything is sanitized, so it runs where the frame's policy lets nothing it draws (an image node, a style's
// `url()`) make a request.
import mermaid from 'mermaid';

let count = 0;

window.renderMermaid = async (source: string, dark: boolean) => {
  mermaid.initialize({
    startOnLoad: false,
    securityLevel: 'strict',
    theme: dark ? 'dark' : 'default',
    // Labels as SVG text: HTML labels are a foreignObject, which the sanitizer removes.
    htmlLabels: false,
    flowchart: { htmlLabels: false },
    suppressErrorRendering: true,
    // Settings a diagram's own `%%{init}%%` can't change.
    secure: ['securityLevel', 'startOnLoad', 'maxTextSize', 'theme', 'themeCSS', 'themeVariables', 'htmlLabels', 'darkMode'],
  });
  return (await mermaid.render(`mermaid-${++count}`, source)).svg;
};
