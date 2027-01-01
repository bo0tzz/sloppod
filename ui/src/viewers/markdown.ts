import './markdown.css';
import { markdownRenderer } from '../lib/markdown-render.ts';
import { reachable } from './links.ts';
import type { Show } from './main.ts';

export const show: Show = async (root, bytes, _name, inline) => {
  const text = new TextDecoder().decode(bytes);
  const article = document.createElement('article');
  article.className = 'markdown';
  article.dataset.testid = 'markdown';
  root.classList.add('document');
  root.append(article);

  const draw = () => {
    article.innerHTML = render(text);
    if (inline) fit();
  };
  const render = markdownRenderer({
    dark: () => document.documentElement.classList.contains('dark'),
    onLoad: draw,
    link(anchor) {
      if (!reachable(anchor.getAttribute('href') ?? '')) anchor.removeAttribute('href');
    },
  });

  // Inline, the card takes the document's height up to its own, and fades out what goes past it.
  const fit = () => {
    const height = Math.ceil(article.getBoundingClientRect().height);
    document.body.classList.toggle('cut', height > innerHeight);
    parent.postMessage({ sloppodViewerHeight: height }, '*');
  };
  if (inline) {
    document.body.classList.add('inline');
    new ResizeObserver(fit).observe(article);
    addEventListener('resize', fit);
  }
  draw();
  return { summary: '', detail: {} };
};
