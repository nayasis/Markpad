<script lang="ts">
	import { invoke, convertFileSrc } from '@tauri-apps/api/core';
	import { listen } from '@tauri-apps/api/event';
	import { currentMonitor, getCurrentWindow, PhysicalPosition, PhysicalSize } from '@tauri-apps/api/window';
	import { onMount, tick, untrack } from 'svelte';
	import { fly } from 'svelte/transition';
	import { openUrl } from '@tauri-apps/plugin-opener';
	import { open, save, ask } from '@tauri-apps/plugin-dialog';
	import { writeImageBinary } from 'tauri-plugin-clipboard-api';
	import Installer from './Installer.svelte';
	import Uninstaller from './Uninstaller.svelte';
	import Settings from './components/Settings.svelte';
	import TitleBar from './components/TitleBar.svelte';
	import Editor from './components/Editor.svelte';
	import Modal from './components/Modal.svelte';
	import ContextMenu, { type ContextMenuItem } from './components/ContextMenu.svelte';

	const appWindow = getCurrentWindow();

	import DOMPurify from 'dompurify';
	import HomePage from './components/HomePage.svelte';
	import { tabManager } from './stores/tabs.svelte.js';
	import { settings } from './stores/settings.svelte.js';
	import { decodeMarkdownPath, encodeMarkdownPath } from './attachment-path.js';
	import { easeTowardScrollEnd, getScrollEndProgress } from './scroll-sync.js';

	// syntax highlighting & latex
	let hljs: any = $state(null);
	let renderMathInElement: any = $state(null);
	let mermaid: any = $state(null);

	import 'highlight.js/styles/github-dark.css';
	import 'katex/dist/katex.min.css';

	let mode = $state<'loading' | 'app' | 'installer' | 'uninstall'>('loading');

	type EditorHandle = {
		insertText: (text: string) => void;
		focus: () => void;
		getScrollLine: () => number | null;
		applyScrollLine: (line: number, endProgress?: number) => void;
		getScrollEndProgress: () => number;
	};

	type ScrollSyncPane = 'editor' | 'viewer';

	/** Preview y offset paired with the fractional source line rendered there. */
	type PreviewScrollAnchor = {
		top: number;
		line: number;
	};

	type PreviewScrollMap = {
		root: HTMLElement;
		scrollHeight: number;
		clientWidth: number;
		anchors: PreviewScrollAnchor[];
	};

	type ViewMode = 'viewer' | 'edit' | 'split';

	type PdfWindowFullscreenState = {
		alwaysOnTop: boolean;
		decorated: boolean;
		maximized: boolean;
		position: { x: number; y: number };
		size: { width: number; height: number };
	};

	let showSettings = $state(false);

	let recentFiles = $state<string[]>([]);
	let isFocused = $state(true);
	let markdownBody = $state<HTMLElement | null>(null);
	let editorPane = $state<Pick<EditorHandle, 'getScrollLine' | 'applyScrollLine' | 'getScrollEndProgress'> | null>(null);
	let liveMode = $state(true);

	let isDragging = $state(false);
	// The pane the user last interacted with drives linked scrolling; scroll events from
	// the following pane are never fed back, which keeps the two panes from fighting.
	let scrollSyncDriver: ScrollSyncPane = 'editor';
	let previewScrollMap: PreviewScrollMap | null = null;
	let pendingScrollSyncFrame = 0;
	let previewImageResizeObserver: ResizeObserver | null = null;
	let activePdfFullscreenContainer: HTMLElement | null = null;
	let activePdfWindowFullscreenState: PdfWindowFullscreenState | null = null;
	let viewMode = $state<ViewMode>((typeof localStorage !== 'undefined' ? (localStorage.getItem('editor.viewMode') as ViewMode | null) : null) ?? 'viewer');

	// derived from tab manager
	let activeTab = $derived(tabManager.activeTab);
	let activeTabSupportsPreview = $derived(tabSupportsPreview(activeTab));
	let isEditing = $derived(!activeTabSupportsPreview || viewMode === 'edit');
	let rawContent = $derived(activeTab?.rawContent ?? '');
	let isSplit = $derived(activeTabSupportsPreview && viewMode === 'split');

	// derived from tab manager
	let currentFile = $derived(tabManager.activeTab?.path ?? '');
	let editorLanguage = $derived(getLanguage(currentFile));
	let htmlContent = $derived(tabManager.activeTab?.content ?? '');
	let sanitizedHtml = $derived(DOMPurify.sanitize(htmlContent));
	let scrollTop = $derived(tabManager.activeTab?.scrollTop ?? 0);
	let isScrolled = $derived(scrollTop > 0);
	let windowTitle = $derived(tabManager.activeTab?.title ?? 'Markpad');
	let isScrollSynced = $derived(tabManager.activeTab?.isScrollSynced ?? false);

	let showHome = $state(false);
	let isFullWidth = $state(localStorage.getItem('isFullWidth') === 'true');
	let editorComponent = $state<EditorHandle | null>(null);

	$effect(() => {
		editorPane = editorComponent;
	});

	$effect(() => {
		localStorage.setItem('isFullWidth', String(isFullWidth));
	});

	$effect(() => {
		localStorage.setItem('editor.viewMode', viewMode);
	});

	$effect(() => {
		if (!liveMode || !currentFile) {
			invoke('unwatch_file').catch(console.error);
			return;
		}

		invoke('watch_file', { path: currentFile }).catch(console.error);
	});

	$effect(() => {
		const activeTabId = tabManager.activeTabId;
		const editorVisible = isEditing || isSplit;

		if (!activeTabId || !editorVisible) return;

		untrack(() => {
			const tab = tabManager.tabs.find((candidate) => candidate.id === activeTabId);
			if (tab) {
				void ensureEditorContentLoaded(tab);
			}
		});
	});

	$effect(() => {
		const activeTabId = tabManager.activeTabId;
		const viewerVisible = !isEditing && !isSplit;

		if (!activeTabId || !viewerVisible) return;

		untrack(() => {
			const tab = tabManager.tabs.find((candidate) => candidate.id === activeTabId);
			if (tab?.isDirty && tabSupportsPreview(tab)) {
				void renderPreviewFromRaw(tab);
			}
		});
	});

	// Theme State
	let theme = $state<'system' | 'dark' | 'light'>('system');

	onMount(() => {
		const storedTheme = localStorage.getItem('theme') as 'system' | 'dark' | 'light' | null;
		if (storedTheme) theme = storedTheme;
		// Clear the forced background color from app.html
		document.documentElement.style.removeProperty('background-color');
	});

	$effect(() => {
		localStorage.setItem('theme', theme);
		invoke('save_theme', { theme }).catch(console.error);

		if (theme === 'system') {
			delete document.documentElement.dataset.theme;
		} else {
			document.documentElement.dataset.theme = theme;
		}

		// Re-initialize mermaid or trigger update if needed
		// Note: Mermaid 10+ usually doesn't support dynamic re-init easily but we can try re-rendering rich content
		if (markdownBody && !isEditing) renderRichContent();
	});

	// ui state
	let tooltip = $state({ show: false, text: '', x: 0, y: 0 });
	let caretEl: HTMLElement;
	let caretAbsoluteTop = 0;
	let modalState = $state<{
		show: boolean;
		title: string;
		message: string;
		kind: 'info' | 'warning' | 'error';
		showSave: boolean;
		resolve: ((v: 'save' | 'discard' | 'cancel') => void) | null;
	}>({
		show: false,
		title: '',
		message: '',
		kind: 'info',
		showSave: false,
		resolve: null,
	});

	let docContextMenu = $state<{
		show: boolean;
		x: number;
		y: number;
		items: ContextMenuItem[];
	}>({
		show: false,
		x: 0,
		y: 0,
		items: [],
	});

	function askCustom(message: string, options: { title: string; kind: 'info' | 'warning' | 'error'; showSave?: boolean }): Promise<'save' | 'discard' | 'cancel'> {
		return new Promise((resolve) => {
			modalState = {
				show: true,
				title: options.title,
				message,
				kind: options.kind,
				showSave: options.showSave ?? false,
				resolve,
			};
		});
	}

	function handleModalSave() {
		if (modalState.resolve) modalState.resolve('save');
		modalState.show = false;
	}

	function handleModalConfirm() {
		if (modalState.resolve) modalState.resolve('discard');
		modalState.show = false;
	}

	function handleModalCancel() {
		if (modalState.resolve) modalState.resolve('cancel');
		modalState.show = false;
	}

	function getLanguage(path: string) {
		if (!path) return 'markdown';
		const ext = path.split('.').pop()?.toLowerCase();
		switch (ext) {
			case 'js':
			case 'jsx':
				return 'javascript';
			case 'ts':
			case 'tsx':
				return 'typescript';
			case 'html':
				return 'html';
			case 'css':
				return 'css';
			case 'json':
				return 'json';
			case 'md':
			case 'markdown':
			case 'mdown':
			case 'mkd':
				return 'markdown';
			default:
				return 'plaintext';
		}
	}

	$effect(() => {
		const _ = tabManager.activeTabId;
		showHome = false;
	});

	function processMarkdownHtml(html: string, filePath: string): string {
		const parser = new DOMParser();
		const doc = parser.parseFromString(html, 'text/html');

		// resolve relative image paths
		for (const img of doc.querySelectorAll('img')) {
			const src = img.getAttribute('src');
			let finalSrc = src;
			if (src && !src.startsWith('http') && !src.startsWith('data:')) {
				const decodedSrc = decodeMarkdownPath(src);
				const resolvedPath = resolvePath(filePath, decodedSrc);
				finalSrc = convertFileSrc(resolvedPath);
				img.setAttribute('src', finalSrc);
				img.setAttribute('data-local-path', resolvedPath);
			}

			if (src) {
				const isPdf = isPdfPath(src);
				const ext = src.split('.').pop()?.toLowerCase();
				const isVideo = ['mp4', 'webm', 'ogg', 'mov'].includes(ext || '');
				const isAudio = ['mp3', 'wav', 'aac', 'flac', 'm4a'].includes(ext || '');

				if (isPdf) {
					replaceWithPdfEmbed(img, finalSrc || '', src);
					continue;
				}

				if (isVideo || isAudio) {
					const media = doc.createElement(isVideo ? 'video' : 'audio');
					media.setAttribute('controls', '');
					media.setAttribute('src', finalSrc || '');
					media.style.maxWidth = '100%';
					if (img.dataset.localPath) media.setAttribute('data-local-path', img.dataset.localPath);

					// Copy attributes
					if (img.hasAttribute('width')) media.setAttribute('width', img.getAttribute('width')!);
					if (img.hasAttribute('height')) media.setAttribute('height', img.getAttribute('height')!);
					if (img.hasAttribute('alt')) media.setAttribute('aria-label', img.getAttribute('alt')!);
					if (img.hasAttribute('title')) media.setAttribute('title', img.getAttribute('title')!);
					if (img.dataset.sourcepos) media.dataset.sourcepos = img.dataset.sourcepos;

					img.replaceWith(media);
					continue;
				}

				if (isYoutubeLink(src)) {
					const videoId = getYoutubeId(src);
					if (videoId) replaceWithYoutubeEmbed(img, videoId);
				}
			}
		}

		// convert youtube links to embeds
		for (const a of doc.querySelectorAll('a')) {
			const href = a.getAttribute('href');
			const resolvedPath = resolveLocalTargetPath(href, filePath);
			if (resolvedPath) {
				a.setAttribute('data-local-path', resolvedPath);
			}
			const fragment = extractLinkFragment(href);
			if (fragment) {
				a.setAttribute('data-local-fragment', fragment);
			}
			if (href && isYoutubeLink(href)) {
				const parent = a.parentElement;
				if (parent && (parent.tagName === 'P' || parent.tagName === 'DIV') && parent.childNodes.length === 1) {
					const videoId = getYoutubeId(href);
					if (videoId) replaceWithYoutubeEmbed(a, videoId);
				}
			} else if (href && isPdfPath(href)) {
				const parent = a.parentElement;
				if (parent && (parent.tagName === 'P' || parent.tagName === 'DIV') && parent.childNodes.length === 1) {
					replacePdfLinkWithEmbed(a, resolvedPath ? convertFileSrc(resolvedPath) : href, href, parent);
				}
			}
		}

		// parse gfm alerts
		for (const bq of doc.querySelectorAll('blockquote')) {
			const firstP = bq.querySelector('p');
			if (firstP) {
				const text = firstP.textContent || '';
				const match = text.match(/^\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]/i);
				if (match) {
					const alertIcons: Record<string, string> = {
						note: '<svg viewBox="0 0 16 16" width="16" height="16" fill="currentColor"><path d="M0 8a8 8 0 1 1 16 0A8 8 0 0 1 0 8Zm8-6.5a6.5 6.5 0 1 0 0 13 6.5 6.5 0 0 0 0-13ZM6.5 7.75A.75.75 0 0 1 7.25 7h1a.75.75 0 0 1 .75.75v2.75h.25a.75.75 0 0 1 0 1.5h-2a.75.75 0 0 1 0-1.5h.25v-2h-.25a.75.75 0 0 1-.75-.75ZM8 6a1 1 0 1 1 0-2 1 1 0 0 1 0 2Z"></path></svg>',
						tip: '<svg viewBox="0 0 16 16" width="16" height="16" fill="currentColor"><path d="M8 1.5c-2.363 0-4 1.69-4 3.75 0 .984.424 1.625.984 2.304l.214.253c.223.264.47.556.673.848.284.411.537.896.621 1.49a.75.75 0 0 1-1.484.21c-.044-.312-.18-.692-.41-1.025-.23-.333-.524-.681-.797-1.004l-.213-.252C2.962 7.325 2.5 6.395 2.5 5.25c0-2.978 2.304-5.25 5.5-5.25S13.5 2.272 13.5 5.25c0 1.145-.462 2.075-1.087 2.819l-.213.252c-.273.323-.567.671-.797 1.004-.23.333-.366.713-.41 1.025a.75.75 0 0 1-1.484-.21c.084-.594.337-1.079.621-1.49.203-.292.45-.584.673-.848l.214-.253c.56-.679.984-1.32.984-2.304 0-2.06-1.637-3.75-4-3.75ZM5.75 12h4.5a.75.75 0 0 1 0 1.5h-4.5a.75.75 0 0 1 0-1.5ZM6.25 14.5h3.5a.75.75 0 0 1 0 1.5h-3.5a.75.75 0 0 1 0-1.5Z"></path></svg>',
						important:
							'<svg viewBox="0 0 16 16" width="16" height="16" fill="currentColor"><path d="M0 1.75C0 .784.784 0 1.75 0h12.5C15.216 0 16 .784 16 1.75v9.5A1.75 1.75 0 0 1 14.25 13H8.06l-2.573 2.573A1.458 1.458 0 0 1 3 14.543V13H1.75A1.75 1.75 0 0 1 0 11.25Zm1.75-.25a.25.25 0 0 0-.25.25v9.5c0 .138.112.25.25.25h2a.75.75 0 0 1 .75.75v2.19l2.72-2.72a.749.749 0 0 1 .53-.22h6.5a.25.25 0 0 0 .25-.25v-9.5a.25.25 0 0 0-.25-.25Zm7 2.25v2.5a.75.75 0 0 1-1.5 0v-2.5a.75.75 0 0 1 1.5 0ZM9 9a1 1 0 1 1-2 0 1 1 0 0 1 2 0Z"></path></svg>',
						warning:
							'<svg viewBox="0 0 16 16" width="16" height="16" fill="currentColor"><path d="M6.457 1.047c.659-1.234 2.427-1.234 3.086 0l6.03 11.315a1.75 1.75 0 0 1-1.543 2.573H1.97a1.75 1.75 0 0 1-1.543-2.573ZM9 4.25a.75.75 0 0 0-1.5 0V9a.75.75 0 0 0 1.5 0ZM9 11a1 1 0 1 0-2 0 1 1 0 0 0 2 0Z"></path></svg>',
						caution:
							'<svg viewBox="0 0 16 16" width="16" height="16" fill="currentColor"><path d="M4.47.22A.749.749 0 0 1 5 0h6c.199 0 .39.079.53.22l4.25 4.25c.141.14.22.331.22.53v6a.749.749 0 0 1-.22.53l-4.25 4.25A.749.749 0 0 1 11 16H5a.749.749 0 0 1-.53-.22L.22 11.53A.749.749 0 0 1 0 11V5c0-.199.079-.39.22-.53Zm.84 1.28L1.5 5.31v5.38l3.81 3.81h5.38l3.81-3.81V5.31L10.69 1.5ZM8 4a.75.75 0 0 1 .75.75v3.5a.75.75 0 0 1-1.5 0v-3.5A.75.75 0 0 1 8 4Zm0 8a1 1 0 1 1 0-2 1 1 0 0 1 0 2Z"></path></svg>',
					};

					const type = match[1].toLowerCase();
					const alertDiv = doc.createElement('div');
					alertDiv.className = `markdown-alert markdown-alert-${type}`;

					const titleP = doc.createElement('p');
					titleP.className = 'markdown-alert-title';
					titleP.innerHTML = `${alertIcons[type] || ''} <span>${type.charAt(0).toUpperCase() + type.slice(1)}</span>`;

					alertDiv.appendChild(titleP);

					firstP.textContent = text.replace(/^\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]/i, '').trim() || '';
					if (firstP.textContent === '' && firstP.nextSibling) firstP.remove();

					while (bq.firstChild) alertDiv.appendChild(bq.firstChild);
					if (bq.dataset.sourcepos) alertDiv.dataset.sourcepos = bq.dataset.sourcepos;
					bq.replaceWith(alertDiv);
				}
			}
		}

		return doc.body.innerHTML;
	}

	function getReusableImageKey(image: Element): string {
		return [
			image.getAttribute('data-local-path') ?? '',
			image.getAttribute('src') ?? '',
			image.getAttribute('alt') ?? '',
			image.getAttribute('title') ?? '',
			image.getAttribute('width') ?? '',
			image.getAttribute('height') ?? '',
		].join('|');
	}

	function reuseStablePreviewImages(nextRoot: ParentNode, currentRoot: ParentNode) {
		const reusableImages = new Map<string, HTMLImageElement[]>();

		for (const image of Array.from(currentRoot.querySelectorAll('img'))) {
			const key = getReusableImageKey(image);
			const existing = reusableImages.get(key);
			if (existing) {
				existing.push(image);
			} else {
				reusableImages.set(key, [image]);
			}
		}

		for (const image of Array.from(nextRoot.querySelectorAll('img'))) {
			const key = getReusableImageKey(image);
			const matches = reusableImages.get(key);
			const reusable = matches?.shift();
			if (reusable) {
				// Source lines shift when text above the image changes, so take the fresh ones.
				const sourcepos = image.getAttribute('data-sourcepos');
				if (sourcepos === null) {
					reusable.removeAttribute('data-sourcepos');
				} else {
					reusable.setAttribute('data-sourcepos', sourcepos);
				}
				image.replaceWith(reusable);
			}
		}
	}

	function updatePreviewMarkup(body: HTMLElement, html: string) {
		previewScrollMap = null;

		if (!isSplit) {
			body.innerHTML = html;
			return;
		}

		const template = document.createElement('template');
		template.innerHTML = html;
		reuseStablePreviewImages(template.content, body);
		body.replaceChildren(template.content);
		scheduleScrollSyncRefresh();
	}

	async function loadMarkdown(filePath: string, options: { navigate?: boolean; skipTabManagement?: boolean; activate?: boolean; fragment?: string | null; linkedFromTabId?: string | null } = {}) {
		showHome = false;
		const normalizedFilePath = normalizeComparablePath(filePath);
		try {
			let targetTabId: string | null = null;
			const shouldActivate = options.activate ?? true;

			if (options.navigate && tabManager.activeTab) {
				tabManager.navigate(tabManager.activeTab.id, filePath);
				targetTabId = tabManager.activeTab.id;
			} else if (!options.skipTabManagement) {
				const existing = tabManager.tabs.find((t) => normalizeComparablePath(t.path) === normalizedFilePath);
				if (existing) {
					if (shouldActivate) {
						tabManager.setActive(existing.id);
					}
					targetTabId = existing.id;
				} else if (shouldActivate && tabManager.activeTab && tabManager.activeTab.path === '') {
					tabManager.updateTabPath(tabManager.activeTab.id, filePath);
					targetTabId = tabManager.activeTab.id;
				} else {
					targetTabId = tabManager.addTab(filePath, '', shouldActivate);
				}
			}
			const activeId = targetTabId ?? tabManager.activeTabId;
			if (!activeId) return;

			const ext = filePath.split('.').pop()?.toLowerCase();
			const isMarkdown = ['md', 'markdown', 'mdown', 'mkd'].includes(ext || '');
			const tab = tabManager.tabs.find((t) => t.id === activeId);

			if (isMarkdown) {
				const html = (await invoke('open_markdown', { path: filePath })) as string;
				const processedInfo = processMarkdownHtml(html, filePath);
				tabManager.updateTabContent(activeId, processedInfo);
			} else {
				const content = (await invoke('read_file_content', { path: filePath })) as string;
				tabManager.setTabRawContent(activeId, content);
			}

			await tick();
			if (options.linkedFromTabId && options.linkedFromTabId !== activeId) {
				tabManager.recordLinkedTabNavigation(options.linkedFromTabId, activeId);
			}
			if (options.fragment && !options.skipTabManagement) {
				tabManager.navigate(activeId, filePath, options.fragment);
			}
			if (options.fragment && shouldActivate && activeId === tabManager.activeTabId) {
				scrollToFragment(options.fragment);
			}
			if (shouldActivate && (viewMode === 'edit' || viewMode === 'split') && tab) {
				void ensureEditorContentLoaded(tab);
			}
			if (filePath) saveRecentFile(filePath);
		} catch (error) {
			console.error('Error loading file:', error);
			const errStr = String(error);
			if (errStr.includes('The system cannot find the file specified') || errStr.includes('No such file or directory')) {
				deleteRecentFile(filePath);
				if (tabManager.activeTab && normalizeComparablePath(tabManager.activeTab.path) === normalizedFilePath) {
					tabManager.closeTab(tabManager.activeTab.id);
				}
			}
		}
	}

	async function renderRichContent() {
		if (!markdownBody) return;

		if (!hljs || !renderMathInElement || !mermaid) return;

		// Initialize Mermaid with theme based on system preference or override
		const isSystemDark = window.matchMedia('(prefers-color-scheme: dark)').matches;
		const effectiveTheme = theme === 'system' ? (isSystemDark ? 'dark' : 'neutral') : theme === 'dark' ? 'dark' : 'neutral';
		mermaid.initialize({ startOnLoad: false, theme: effectiveTheme });

		// Process code blocks
		const codeBlocks = Array.from(markdownBody.querySelectorAll('pre code'));
		for (const block of codeBlocks) {
			const codeEl = block as HTMLElement;
			const preEl = codeEl.parentElement as HTMLPreElement;

			// Check for Mermaid blocks
			if (codeEl.classList.contains('language-mermaid')) {
				try {
					const mermaidCode = codeEl.textContent || '';
					const id = `mermaid-${Date.now()}-${Math.floor(Math.random() * 10000)}`;

					// Render the diagram
					const { svg } = await mermaid.render(id, mermaidCode);

					// Create container and replace the <pre> block
					const container = document.createElement('div');
					container.className = 'mermaid-diagram';
					if (preEl.dataset.sourcepos) {
						container.dataset.sourcepos = preEl.dataset.sourcepos;
					}
					// Allow foreignObject for Mermaid text rendering
					container.innerHTML = DOMPurify.sanitize(svg, {
						ADD_TAGS: ['foreignObject'],
						ADD_ATTR: ['dominant-baseline', 'text-anchor'],
					});
					linkMermaidInternalNodes(container);
					preEl.replaceWith(container);
				} catch (error) {
					console.error('Failed to render Mermaid diagram:', error);
					// Display error in place of diagram
					const errorDiv = document.createElement('div');
					errorDiv.className = 'mermaid-error';
					if (preEl.dataset.sourcepos) {
						errorDiv.dataset.sourcepos = preEl.dataset.sourcepos;
					}
					errorDiv.style.color = 'red';
					errorDiv.style.padding = '1em';
					errorDiv.textContent = `Error rendering Mermaid diagram: ${error}`;
					preEl.replaceWith(errorDiv);
				}
				continue; // Skip highlight.js for this block
			}

			// Existing highlight.js logic
			// Check if language was explicitly specified BEFORE highlight.js runs
			const hasExplicitLang = Array.from(codeEl.classList).some((c) => c.startsWith('language-'));
			
			// Only highlight if explicit language is specified
			if (hasExplicitLang) {
				hljs.highlightElement(codeEl);
			}

			const langClass = Array.from(codeEl.classList).find((c) => c.startsWith('language-'));

			if (preEl && preEl.tagName === 'PRE') {
				preEl.querySelectorAll('.lang-label').forEach((l) => l.remove());
				const codeContent = codeEl.textContent || '';
				const existingWrapper = preEl.parentElement?.classList.contains('code-block-shell') ? preEl.parentElement as HTMLDivElement : null;
				existingWrapper?.querySelectorAll(':scope > .lang-label').forEach((l) => l.remove());

				const wrapper = existingWrapper ?? document.createElement('div');
				if (!existingWrapper) {
					wrapper.className = 'code-block-shell';
					if (preEl.dataset.sourcepos) {
						wrapper.dataset.sourcepos = preEl.dataset.sourcepos;
					}
					preEl.replaceWith(wrapper);
					wrapper.appendChild(preEl);
				}

				const copyCode = () => {
					const codeToCopy = codeContent.replace(/\n$/, '');
					navigator.clipboard.writeText(codeToCopy).then(() => {
						const originalContent = label.innerHTML;
						label.innerHTML = 'Copied!';
						label.classList.add('copied');
						setTimeout(() => {
							label.innerHTML = originalContent;
							label.classList.remove('copied');
						}, 1500);
					}).catch((err) => {
						console.error('Failed to copy code:', err);
					});
				};

				const label = document.createElement('button');
				label.className = 'lang-label';
				label.title = 'Click to copy code';
				label.onclick = copyCode;

				if (hasExplicitLang && langClass) {
					label.textContent = langClass.replace('language-', '');
					wrapper.appendChild(label);
				} else {
					label.innerHTML = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="9" width="13" height="13" rx="2" ry="2"></rect><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"></path></svg>`;
					wrapper.appendChild(label);
				}
			}
		}

		// KaTeX math rendering
		renderMathInElement(markdownBody, {
			delimiters: [
				{ left: '$$', right: '$$', display: true },
				{ left: '$', right: '$', display: false },
				{ left: '\\(', right: '\\)', display: false },
				{ left: '\\[', right: '\\]', display: true },
			],
			throwOnError: false,
		});

		// Handle local links directly on the anchor so browser navigation never wins.
		const localLinks = markdownBody.querySelectorAll('a[data-local-path]');
		localLinks.forEach((link) => {
			const anchor = link as HTMLAnchorElement;
			const localPath = anchor.dataset.localPath;
			const localFragment = anchor.dataset.localFragment;
			if (!localPath) return;

			const oldListener = (anchor as any)._localClickHandler;
			if (oldListener) {
				anchor.removeEventListener('click', oldListener);
			}

			const handler = async (e: MouseEvent) => {
				e.preventDefault();
				e.stopPropagation();
				await openLocalTarget(localPath, localFragment);
			};

			anchor.addEventListener('click', handler);
			(anchor as any)._localClickHandler = handler;
		});

		attachPdfEmbedHandlers();

		refreshPreviewImageObservers();
		scheduleScrollSyncRefresh();
	}

	async function openLocalTarget(localPath: string, fragment?: string | null) {
		const linkedFromTabId = tabManager.activeTabId;

		try {
			const isMarkdown = ['.md', '.markdown', '.mdown', '.mkd'].some((ext) => localPath.toLowerCase().endsWith(ext));
			if (isMarkdown) {
				await loadMarkdown(localPath, { fragment, linkedFromTabId });
			} else {
				await invoke('open_file', { path: localPath });
			}
		} catch (error) {
			console.error('Failed to open local link:', error);
			await askCustom(
				`Failed to open file: ${error}`,
				{ title: 'Error', kind: 'error' }
			);
		}
	}

	/** Same rule as wikilinks: a name without a file extension refers to a `.md` note. */
	function hasFileExtension(name: string): boolean {
		return /[^/\\]\.[a-z0-9]{1,5}$/i.test(name);
	}

	/**
	 * Obsidian's `class A,B internal-link;` turns Mermaid nodes into links to the note named by
	 * the node text (optionally `Note#Heading`), resolved next to the current file.
	 */
	function linkMermaidInternalNodes(diagram: HTMLElement) {
		if (!currentFile) return;

		for (const node of Array.from(diagram.querySelectorAll('g.internal-link'))) {
			const [name, heading] = (node.textContent ?? '').trim().split('#', 2).map((part) => part.trim());
			if (!name) continue;

			const localPath = resolvePath(currentFile, hasFileExtension(name) ? name : `${name}.md`);
			node.setAttribute('role', 'link');
			node.addEventListener('click', (e) => {
				e.preventDefault();
				e.stopPropagation();
				void openLocalTarget(localPath, heading || null);
			});
		}
	}

	/** Re-align the following pane after the preview layout changed (render, resize, images). */
	function scheduleScrollSyncRefresh(source: ScrollSyncPane = scrollSyncDriver) {
		previewScrollMap = null;
		if (!isSplit || !isScrollSynced) return;

		if (pendingScrollSyncFrame) {
			cancelAnimationFrame(pendingScrollSyncFrame);
		}

		pendingScrollSyncFrame = requestAnimationFrame(() => {
			pendingScrollSyncFrame = 0;

			if (source === 'viewer') {
				syncEditorToPreview();
			} else {
				syncPreviewToEditor();
			}
		});
	}

	function refreshPreviewImageObservers() {
		previewImageResizeObserver?.disconnect();
		previewImageResizeObserver = null;

		if (!markdownBody || typeof ResizeObserver === 'undefined') return;

		const images = Array.from(markdownBody.querySelectorAll('img'));
		const pdfEmbeds = Array.from(markdownBody.querySelectorAll('.markdown-pdf-embed'));
		const resizeTargets = [...images, ...pdfEmbeds];
		if (!resizeTargets.length) return;

		previewImageResizeObserver = new ResizeObserver(() => {
			scheduleScrollSyncRefresh();
		});

		for (const target of resizeTargets) {
			previewImageResizeObserver.observe(target);
		}

		for (const image of images) {
			if (!image.complete) {
				image.addEventListener('load', () => scheduleScrollSyncRefresh(), { once: true });
				image.addEventListener('error', () => scheduleScrollSyncRefresh(), { once: true });
			}
		}
	}

	$effect(() => {
		const body = markdownBody;
		if (!body) return;

		updatePreviewMarkup(body, htmlContent);
	});

	$effect(() => {
		const handleFullscreenChange = () => {
			const fullscreenElement = document.fullscreenElement as HTMLElement | null;
			if (fullscreenElement?.classList.contains('markdown-pdf-embed')) {
				activePdfFullscreenContainer = fullscreenElement;
				attachPdfEmbedHandlers();
				return;
			}

			if (!activePdfFullscreenContainer) return;

			activePdfFullscreenContainer = null;
			void restorePdfWindowFullscreenState();
			attachPdfEmbedHandlers();
		};

		document.addEventListener('fullscreenchange', handleFullscreenChange);
		return () => {
			document.removeEventListener('fullscreenchange', handleFullscreenChange);
		};
	});

	$effect(() => {
		if (htmlContent && markdownBody && !isEditing && hljs && renderMathInElement && mermaid) renderRichContent();
	});

	$effect(() => {
		const body = markdownBody;
		if (!body || typeof ResizeObserver === 'undefined') return;

		const observer = new ResizeObserver(() => {
			scheduleScrollSyncRefresh();
		});
		observer.observe(body);

		return () => {
			observer.disconnect();
		};
	});

	$effect(() => {
		if (!isSplit || !isScrollSynced || !markdownBody || !editorPane) return;

		scrollSyncDriver = 'editor';
		scheduleScrollSyncRefresh('editor');
	});

	$effect(() => {
		// Depend on the ID and body existence to trigger restore
		const id = tabManager.activeTabId;
		const body = markdownBody;

		if (id && body) {
			untrack(() => {
				const tab = tabManager.tabs.find((t) => t.id === id);
				if (tab) {
					let scrolled = false;

					// Map the anchor line (kept roughly 60px below the top) back through the
					// scroll-sync mapping, which also covers lines between blocks.
					if (tab.anchorLine > 0 && getPreviewScrollAnchors(body).length > 1) {
						body.scrollTop = Math.max(0, getPreviewTopForLine(body, tab.anchorLine) - 60);
						scrolled = true;
					}

					if (!scrolled) {
						if (body.scrollHeight > body.clientHeight && tab.scrollPercentage > 0) {
							const targetScroll = tab.scrollPercentage * (body.scrollHeight - body.clientHeight);
							body.scrollTop = targetScroll;
						} else {
							body.scrollTop = tab.scrollTop;
						}
					}
				}
			});
		}
	});

	$effect(() => {
		return () => {
			if (pendingScrollSyncFrame) {
				cancelAnimationFrame(pendingScrollSyncFrame);
			}
			previewImageResizeObserver?.disconnect();
		};
	});

	$effect(() => {
		if (markdownBody && !isEditing && tabManager.activeTabId) {
			tick().then(() => {
				markdownBody?.focus({ preventScroll: true });
			});
		}
	});

	function parseSourceLineRange(el: HTMLElement): { start: number; end: number } | null {
		const [start, end] = (el.dataset.sourcepos ?? '').split('-');
		const startLine = parseInt(start?.split(':')[0] ?? '', 10);
		const endLine = parseInt(end?.split(':')[0] ?? '', 10);

		if (isNaN(startLine) || isNaN(endLine)) return null;
		return { start: startLine, end: Math.max(startLine, endLine) };
	}

	/**
	 * Map preview y offsets to fractional source lines the way Obsidian's reading view does:
	 * every top-level block is one section spanning from its start line to the next block's
	 * start line, and from its top to the next block's top (trailing margin included), with
	 * linear interpolation in between. Nested lists, tables and quotes are single sections.
	 */
	function getPreviewScrollAnchors(root: HTMLElement): PreviewScrollAnchor[] {
		if (
			previewScrollMap &&
			previewScrollMap.root === root &&
			previewScrollMap.scrollHeight === root.scrollHeight &&
			previewScrollMap.clientWidth === root.clientWidth
		) {
			return previewScrollMap.anchors;
		}

		const rootRect = root.getBoundingClientRect();
		// CSS zoom scales client rects but not scrollTop, so convert back to scroll space.
		const scale = root.offsetHeight > 0 && rootRect.height > 0 ? rootRect.height / root.offsetHeight : 1;
		const toScrollY = (clientY: number) => (clientY - rootRect.top) / scale - root.clientTop + root.scrollTop;

		// Line 1 sits at scrollTop 0, so the top padding belongs to the first section.
		const anchors: PreviewScrollAnchor[] = [{ top: 0, line: 1 }];
		const pushAnchor = (point: PreviewScrollAnchor): boolean => {
			// Keep both keys increasing so the mapping is invertible; out-of-order blocks
			// (e.g. footnotes rendered at the end) are skipped.
			const last = anchors[anchors.length - 1];
			if (point.line <= last.line || point.top < last.top) return false;

			anchors.push(point);
			return true;
		};

		let lastSection: { bottom: number; end: number } | null = null;
		for (const block of Array.from(root.children)) {
			if (!(block instanceof HTMLElement) || block.offsetHeight === 0) continue;

			const mapped = block.matches('[data-sourcepos]') ? block : block.querySelector<HTMLElement>('[data-sourcepos]');
			const range = mapped ? parseSourceLineRange(mapped) : null;
			if (!range) continue;

			const rect = block.getBoundingClientRect();
			// A skipped block must not close the mapping, or the real last section loses its end.
			if (pushAnchor({ top: toScrollY(rect.top), line: range.start })) {
				lastSection = { bottom: toScrollY(rect.bottom), end: range.end };
			}
		}

		// The last section ends at its own bottom; positions beyond it clamp to its end line.
		if (lastSection) pushAnchor({ top: lastSection.bottom, line: lastSection.end + 1 });

		previewScrollMap = {
			root,
			scrollHeight: root.scrollHeight,
			clientWidth: root.clientWidth,
			anchors,
		};
		return anchors;
	}

	/** Index of the last anchor whose `key` is <= value (anchors are sorted by both keys). */
	function findAnchorIndex(anchors: PreviewScrollAnchor[], key: keyof PreviewScrollAnchor, value: number): number {
		let low = 0;
		let high = anchors.length - 1;

		while (low < high) {
			const mid = Math.ceil((low + high) / 2);
			if (anchors[mid][key] <= value) {
				low = mid;
			} else {
				high = mid - 1;
			}
		}

		return low;
	}

	function getPreviewLineAt(root: HTMLElement, y: number): number {
		const anchors = getPreviewScrollAnchors(root);
		const index = findAnchorIndex(anchors, 'top', y);
		const from = anchors[index];
		const to = anchors[index + 1];

		if (!to || to.top <= from.top) return from.line;
		return from.line + ((y - from.top) / (to.top - from.top)) * (to.line - from.line);
	}

	function getPreviewTopForLine(root: HTMLElement, line: number): number {
		const anchors = getPreviewScrollAnchors(root);
		const index = findAnchorIndex(anchors, 'line', line);
		const from = anchors[index];
		const to = anchors[index + 1];

		if (!to) return from.top;
		return from.top + ((line - from.line) / (to.line - from.line)) * (to.top - from.top);
	}

	function syncPreviewToEditor(line: number | null = editorPane?.getScrollLine() ?? null) {
		const body = markdownBody;
		if (!tabManager.activeTab?.isScrollSynced || line === null || !body) return;

		const maxScrollTop = Math.max(0, body.scrollHeight - body.clientHeight);
		const lineTop = Math.min(maxScrollTop, Math.max(0, getPreviewTopForLine(body, line)));
		const targetScroll = easeTowardScrollEnd(lineTop, maxScrollTop, editorPane?.getScrollEndProgress() ?? 0);

		if (Math.abs(body.scrollTop - targetScroll) >= 1) {
			body.scrollTop = targetScroll;
		}
	}

	function syncEditorToPreview() {
		const body = markdownBody;
		if (!tabManager.activeTab?.isScrollSynced || !editorPane || !body) return;

		const endProgress = getScrollEndProgress(body.scrollTop, body.scrollHeight, body.clientHeight);
		editorPane.applyScrollLine(getPreviewLineAt(body, body.scrollTop), endProgress);
	}

	function handleEditorScrollSync(line: number) {
		if (scrollSyncDriver !== 'editor') return;
		syncPreviewToEditor(line);
	}

	function setScrollSyncDriver(pane: ScrollSyncPane) {
		scrollSyncDriver = pane;
	}

	function syncPreviewState(target: HTMLElement, syncEditor = false) {
		if (tabManager.activeTabId) {
			tabManager.updateTabScroll(tabManager.activeTabId, target.scrollTop);

			if (target.scrollHeight > target.clientHeight) {
				const percentage = target.scrollTop / (target.scrollHeight - target.clientHeight);
				tabManager.updateTabScrollPercentage(tabManager.activeTabId, percentage);
			} else {
				tabManager.updateTabScrollPercentage(tabManager.activeTabId, 0);
			}

			// Fractional line roughly 60px below the top; restored through the same mapping.
			tabManager.updateTabAnchorLine(tabManager.activeTabId, getPreviewLineAt(target, target.scrollTop + 60));
		}

		if (syncEditor) {
			syncEditorToPreview();
		}
	}

	function handleScroll(e: Event) {
		syncPreviewState(e.currentTarget as HTMLElement, scrollSyncDriver === 'viewer');
	}

	function saveRecentFile(path: string) {
		const normalizedPath = normalizeComparablePath(path);
		let files = [...recentFiles].filter((f) => normalizeComparablePath(f) !== normalizedPath);
		files.unshift(path);
		recentFiles = files.slice(0, 9);
		localStorage.setItem('recent-files', JSON.stringify(recentFiles));
	}

	function tabSupportsPreview(tab: typeof tabManager.activeTab) {
		if (!tab || tab.path === 'HOME') return false;
		if (tab.path === '') return true;

		const ext = tab.path.split('.').pop()?.toLowerCase() || '';
		return ['md', 'markdown', 'mdown', 'mkd'].includes(ext);
	}

	async function ensureEditorContentLoaded(tab = tabManager.activeTab) {
		if (!tab || !tab.path || tab.path === 'HOME' || tab.isDirty) return;

		try {
			const content = (await invoke('read_file_content', { path: tab.path })) as string;
			if (tabManager.activeTabId !== tab.id) return;

			tab.rawContent = content;
			tab.originalContent = content;
			tab.isDirty = false;
		} catch (error) {
			console.error('Failed to load file for editing', error);
		}
	}

	async function renderPreviewFromRaw(tab = tabManager.activeTab) {
		if (!tab || !tabSupportsPreview(tab)) return;

		try {
			const html = (await invoke('render_markdown', { content: tab.rawContent })) as string;
			const processedInfo = processMarkdownHtml(html, tab.path);
			tabManager.updateTabContent(tab.id, processedInfo);
		} catch (error) {
			console.error('Failed to render markdown preview', error);
		}
	}

	async function reloadTabFromDisk(tab = tabManager.activeTab) {
		if (!tab || !tab.path || tab.path === 'HOME' || tab.isDirty) return;

		if (tabSupportsPreview(tab) && !isEditing && !isSplit) {
			await loadMarkdown(tab.path, { skipTabManagement: true, activate: false });
			return;
		}

		try {
			const content = (await invoke('read_file_content', { path: tab.path })) as string;
			if (tabManager.activeTabId !== tab.id) return;

			tabManager.setTabRawContent(tab.id, content);

			if (tabSupportsPreview(tab)) {
				await renderPreviewFromRaw(tab);
			}
		} catch (error) {
			console.error('Failed to reload file from disk', error);
		}
	}

	async function setViewMode(nextMode: ViewMode, autoSave = false) {
		const tab = tabManager.activeTab;
		if (!tab) return;

		const currentMode: ViewMode = isSplit ? 'split' : isEditing ? 'edit' : 'viewer';
		if (currentMode === nextMode) return;

		if (nextMode === 'viewer') {
			if ((isEditing || isSplit) && tab.isDirty && tab.path !== '') {
				if (autoSave) {
					const success = await saveContent();
					if (!success) return;
				} else {
					const response = await askCustom('You have unsaved changes. Do you want to save them before returning to view mode?', {
						title: 'Unsaved Changes',
						kind: 'warning',
						showSave: true,
					});

					if (response === 'cancel') return;
					if (response === 'save') {
						const success = await saveContent();
						if (!success) return;
					} else if (response === 'discard') {
						tab.rawContent = tab.originalContent;
					}
				}
			}

			viewMode = 'viewer';
			if (tab.path !== '') {
				tab.isDirty = false;
				await loadMarkdown(tab.path, { skipTabManagement: true, activate: false });
			} else {
				await renderPreviewFromRaw(tab);
			}
			return;
		}

		await ensureEditorContentLoaded(tab);
		viewMode = nextMode;

		if (nextMode === 'split') {
			tabManager.setSplitEnabled(tab.id, true);
		}
	}

	function loadRecentFiles() {
		const stored = localStorage.getItem('recent-files');
		if (stored) {
			try {
				recentFiles = JSON.parse(stored);
			} catch (e) {
				console.error('Error parsing recent files:', e);
			}
		}
	}

	function deleteRecentFile(path: string) {
		const normalizedPath = normalizeComparablePath(path);
		recentFiles = recentFiles.filter((f) => normalizeComparablePath(f) !== normalizedPath);
		localStorage.setItem('recent-files', JSON.stringify(recentFiles));
	}

	function removeRecentFile(path: string, event: MouseEvent) {
		event.stopPropagation();
		deleteRecentFile(path);
		if (normalizeComparablePath(currentFile) === normalizeComparablePath(path)) tabManager.closeTab(tabManager.activeTabId!);
	}

	function normalizeComparablePath(path: string) {
		const normalized = path.replace(/\\/g, '/');
		return normalized.match(/^[a-zA-Z]:\//) ? normalized.toLowerCase() : normalized;
	}

	function extractLinkFragment(rawPath: string | null) {
		if (!rawPath) return null;
		const hashIndex = rawPath.indexOf('#');
		if (hashIndex === -1 || hashIndex === rawPath.length - 1) return null;

		try {
			return decodeURIComponent(rawPath.slice(hashIndex + 1));
		} catch {
			return rawPath.slice(hashIndex + 1);
		}
	}

	function normalizeFragmentIdentifier(value: string) {
		return value
			.trim()
			.toLowerCase()
			.replace(/[%\s]+/g, '-')
			.replace(/-+/g, '-');
	}

	function findFragmentTarget(fragment: string) {
		if (!markdownBody) return null;

		const exact = document.getElementById(fragment);
		if (exact && markdownBody.contains(exact)) {
			return exact.classList.contains('anchor') ? (exact.parentElement as HTMLElement | null) ?? exact : exact;
		}

		const normalizedFragment = normalizeFragmentIdentifier(fragment);
		const candidates = Array.from(markdownBody.querySelectorAll('[id]')) as HTMLElement[];
		for (const candidate of candidates) {
			const candidateId = candidate.getAttribute('id');
			if (!candidateId) continue;
			if (normalizeFragmentIdentifier(candidateId) === normalizedFragment) {
				return candidate.classList.contains('anchor') ? (candidate.parentElement as HTMLElement | null) ?? candidate : candidate;
			}
		}

		return null;
	}

	function scrollToFragment(fragment: string) {
		if (!markdownBody) return;

		const target = findFragmentTarget(fragment);
		if (!target) return;

		const targetScroll = Math.max(0, target.offsetTop - 60);
		if (Math.abs(markdownBody.scrollTop - targetScroll) > 5) {
			markdownBody.scrollTop = targetScroll;
		}

		scrollSyncDriver = 'viewer';
		syncPreviewState(markdownBody, true);
	}

	function scrollPreviewToTop() {
		if (!markdownBody) return;

		if (markdownBody.scrollTop !== 0) {
			markdownBody.scrollTop = 0;
		}

		scrollSyncDriver = 'viewer';
		syncPreviewState(markdownBody, true);
	}

	function navigateToHistoryLocation(location: { path: string; fragment: string | null }) {
		const activePath = tabManager.activeTab?.path ?? '';
		if (normalizeComparablePath(activePath) === normalizeComparablePath(location.path)) {
			if (location.fragment) {
				scrollToFragment(location.fragment);
			} else {
				scrollPreviewToTop();
			}
			return;
		}

		loadMarkdown(location.path, { skipTabManagement: true, fragment: location.fragment });
	}

	function resolvePath(basePath: string, relativePath: string) {
		if (relativePath.match(/^[a-zA-Z]:/) || relativePath.startsWith('/')) return relativePath;
		const parts = basePath.split(/[/\\]/);
		parts.pop();
		for (const p of relativePath.split(/[/\\]/)) {
			if (p === '.') continue;
			if (p === '..') parts.pop();
			else parts.push(p);
		}
		return parts.join('/');
	}

	function isImageFile(filename: string): boolean {
		const ext = filename.split('.').pop()?.toLowerCase();
		return ['png', 'jpg', 'jpeg', 'gif', 'webp', 'svg', 'bmp'].includes(ext || '');
	}

	function sanitizeFilename(filename: string): string {
		const basename = filename.split(/[/\\]/).pop() || 'file';

		const lastDotIndex = basename.lastIndexOf('.');
		const name = lastDotIndex > 0 ? basename.slice(0, lastDotIndex) : basename;
		const ext = lastDotIndex > 0 ? basename.slice(lastDotIndex) : '';

		const cleanedName = name
			.replace(/[<>:"/\\|?*\x00-\x1F]/g, '')
			.replace(/[. ]+$/g, '')
			.trim()
			.substring(0, 200);
		const cleanedExt = ext.replace(/[<>:"/\\|?*\x00-\x1F]/g, '');

		if (cleanedName.length < 1) {
			const now = new Date();
			const dateStr = now.toISOString().slice(0, 19).replace(/[-:T]/g, '').replace(/(\d{8})(\d{6})/, '$1_$2');
			const randomStr = Math.random().toString(36).substring(2, 10);
			return `${dateStr}_${randomStr}${cleanedExt}`;
		}

		return cleanedName + cleanedExt;
	}

	async function handleEditorFileDrop(paths: string[]) {
		const currentTab = tabManager.activeTab;
		if (!currentTab?.path) {
			await askCustom(
				'Please save the document first before dropping files.',
				{ title: 'Save Required', kind: 'warning' }
			);
			return;
		}

		const insertedTexts: string[] = [];

		for (const sourcePath of paths) {
			try {
				const originalFilename = sourcePath.split(/[/\\]/).pop() || 'file';
				const isImage = isImageFile(originalFilename);
				const targetFilename = sanitizeFilename(originalFilename);

				const relativePath = await invoke<string>('copy_file_to_attachment', {
					sourcePath,
					documentPath: currentTab.path,
					targetFilename,
					isImage
				});
				const markdownPath = encodeMarkdownPath(relativePath);

				// Use original filename for alt text (remove extension)
				const nameWithoutExt = originalFilename.replace(/\.[^/.]+$/, '');

				const text = isImage
					? `![${nameWithoutExt}](${markdownPath})`
					: `[${originalFilename}](${markdownPath})`;

				insertedTexts.push(text);
			} catch (error) {
				console.error('Failed to copy file:', error);
				await askCustom(
					`Failed to add file: ${error}`,
					{ title: 'Error', kind: 'error' }
				);
			}
		}

		if (insertedTexts.length > 0) {
			editorComponent?.insertText(insertedTexts.join('\n'));
		}

		// Focus window and editor after all files are processed
		if (insertedTexts.length > 0) {
			await tick(); // Wait for DOM updates

			// Focus Tauri window at OS level - try multiple times with delay
			try {
				const appWindow = getCurrentWindow();

				// First attempt - immediate
				await appWindow.setFocus();

				// Second attempt - with delay to overcome drag event focus steal
				setTimeout(async () => {
					try {
						await appWindow.setFocus();
						editorComponent?.focus();
					} catch (e) {
						console.error('Failed delayed window focus:', e);
					}
				}, 100);

			} catch (error) {
				console.error('Failed to focus window:', error);
			}

			// Focus Monaco editor immediately
			editorComponent?.focus();
		}
	}

	function isYoutubeLink(url: string) {
		return url.includes('youtube.com/watch') || url.includes('youtu.be/');
	}

	function getYoutubeId(url: string) {
		const match = url.match(/^.*(youtu.be\/|v\/|u\/\w\/|embed\/|watch\?v=|\&v=)([^#\&\?]*).*/);
		return match && match[2].length === 11 ? match[2] : null;
	}

	function isPdfPath(path: string | null) {
		return path?.split('#')[0].split('?')[0].split('.').pop()?.toLowerCase() === 'pdf';
	}

	function replaceWithYoutubeEmbed(element: Element, videoId: string) {
		const container = element.ownerDocument.createElement('div');
		container.className = 'video-container';
		const iframe = element.ownerDocument.createElement('iframe');
		iframe.src = `https://www.youtube.com/embed/${videoId}`;
		iframe.title = 'YouTube video player';
		iframe.frameBorder = '0';
		iframe.allow = 'accelerometer; autoplay; clipboard-write; encrypted-media; gyroscope; picture-in-picture; web-share';
		iframe.allowFullscreen = true;
		container.appendChild(iframe);
		const sourcepos = element.getAttribute('data-sourcepos');
		if (sourcepos) container.setAttribute('data-sourcepos', sourcepos);
		element.replaceWith(container);
	}

	function appendPdfActionButton(actions: HTMLElement, action: string, label: string) {
		const button = actions.ownerDocument.createElement('button');
		button.type = 'button';
		button.dataset.pdfAction = action;
		button.textContent = label;
		actions.appendChild(button);
	}

	function appendPdfToolbarActions(actions: HTMLElement, toggleLabel: string) {
		for (const [action, label] of [
			['toggle', toggleLabel],
			['fullscreen', 'Fullscreen'],
			['open', 'Open'],
			['copy-path', 'Copy Path'],
		]) {
			appendPdfActionButton(actions, action, label);
		}
	}

	function parsePdfSizeSpec(value: string): { width: string | null; height: string | null } | null {
		const trimmed = value.trim();
		if (!trimmed) return null;

		if (trimmed.includes('x')) {
			const [widthRaw, heightRaw] = trimmed.split('x', 2);
			const width = widthRaw.trim();
			const height = heightRaw.trim();
			if ((width && !/^\d+$/.test(width)) || (height && !/^\d+$/.test(height))) {
				return null;
			}
			if (!width && !height) return null;
			return {
				width: width || null,
				height: height || null,
			};
		}

		return /^\d+$/.test(trimmed)
			? {
					width: trimmed,
					height: null,
				}
			: null;
	}

	function formatPdfSizeSpec(width: string | null, height: string | null): string | null {
		if (width && height) return `${width}x${height}`;
		if (width) return width;
		if (height) return `x${height}`;
		return null;
	}

	function parseMarkdownPdfAlt(alt: string): { actualAlt: string; width: string | null; height: string | null } {
		const parts = alt.split('|');
		if (parts.length === 0) {
			return { actualAlt: alt, width: null, height: null };
		}

		let working = [...parts];
		if (working.at(-1)?.trim().toLowerCase() === 'hidden') {
			working = working.slice(0, -1);
		}

		let width: string | null = null;
		let height: string | null = null;
		if (working.length > 1) {
			const size = parsePdfSizeSpec(working.at(-1) ?? '');
			if (size) {
				width = size.width;
				height = size.height;
				working = working.slice(0, -1);
			}
		}

		return {
			actualAlt: working.join('|'),
			width,
			height,
		};
	}

	function getPdfTargetVariants(markdownTarget: string): Set<string> {
		const variants = new Set<string>();
		const raw = markdownTarget.trim();
		if (!raw) return variants;

		variants.add(raw);
		const withoutSuffix = raw.split('#')[0].split('?')[0];
		variants.add(withoutSuffix);

		const decoded = decodeMarkdownPath(withoutSuffix);
		variants.add(decoded);
		variants.add(encodeMarkdownPath(decoded));

		return variants;
	}

	function matchesPdfTarget(target: string, variants: Set<string>): boolean {
		const trimmed = target.trim();
		if (variants.has(trimmed)) return true;

		const normalized = trimmed.split('#')[0].split('?')[0];
		if (variants.has(normalized)) return true;

		return variants.has(decodeMarkdownPath(normalized));
	}

	function buildPdfImageMarkdown(target: string, alt: string, width: string | null, height: string | null, hidden: boolean): string {
		let formattedAlt = alt;
		const size = formatPdfSizeSpec(width, height);
		if (size) {
			formattedAlt += `|${size}`;
		}
		if (hidden) {
			formattedAlt += '|hidden';
		}
		return `![${formattedAlt}](${target})`;
	}

	function buildPdfObsidianMarkdown(target: string, width: string | null, height: string | null, hidden: boolean): string {
		let suffix = '';
		const size = formatPdfSizeSpec(width, height);
		if (size) {
			suffix += `|${size}`;
		}
		if (hidden) {
			suffix += '|hidden';
		}
		return `![[${target}${suffix}]]`;
	}

	function rewritePdfVisibilityInContent(
		content: string,
		markdownTarget: string,
		hidden: boolean,
		fallbackTitle: string,
		width: string | null,
		height: string | null,
	): string {
		const targetVariants = getPdfTargetVariants(markdownTarget);
		let updated = false;

		const obsidianUpdated = content.replace(/!\[\[([^\]]+)\]\]/g, (match, inner: string) => {
			if (updated) return match;

			const parts = inner.split('|');
			const target = parts.shift()?.trim();
			if (!target || !matchesPdfTarget(target, targetVariants)) return match;

			let working = [...parts];
			if (working.at(-1)?.trim().toLowerCase() === 'hidden') {
				working = working.slice(0, -1);
			}

			let nextWidth = width;
			let nextHeight = height;
			if (working.length > 0) {
				const size = parsePdfSizeSpec(working.at(-1) ?? '');
				if (size) {
					nextWidth = size.width;
					nextHeight = size.height;
				}
			}

			updated = true;
			return buildPdfObsidianMarkdown(target, nextWidth, nextHeight, hidden);
		});

		if (updated) return obsidianUpdated;

		const imageUpdated = content.replace(/!\[([^\]]*)\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g, (match, alt: string, target: string) => {
			if (updated || !matchesPdfTarget(target, targetVariants)) return match;

			const parsed = parseMarkdownPdfAlt(alt);
			updated = true;
			return buildPdfImageMarkdown(
				target,
				parsed.actualAlt || fallbackTitle,
				parsed.width ?? width,
				parsed.height ?? height,
				hidden,
			);
		});

		if (updated) return imageUpdated;

		return content.replace(/\[([^\]]+)\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g, (match, label: string, target: string, offset: number) => {
			if (updated || (offset > 0 && content[offset - 1] === '!') || !matchesPdfTarget(target, targetVariants)) return match;

			updated = true;
			return buildPdfImageMarkdown(target, label.trim() || fallbackTitle, width, height, hidden);
		});
	}

	async function persistPdfVisibility(container: HTMLElement, hidden: boolean) {
		const tab = tabManager.activeTab;
		if (!tab?.path) return;

		const markdownTarget = container.dataset.markdownTarget ?? container.dataset.localPath ?? container.dataset.pdfSrc;
		if (!markdownTarget) return;

		const title = (container.querySelector('.markdown-pdf-title') as HTMLElement | null)?.textContent?.trim() || 'PDF';
		const width = container.style.width ? container.style.width.replace(/px$/, '') : null;
		const rawHeight = container.style.getPropertyValue('--pdf-height').trim();
		const height = rawHeight ? rawHeight.replace(/px$/, '') : null;
		const baseContent = isSplit ? tab.rawContent : await invoke<string>('read_file_content', { path: tab.path });
		const nextContent = rewritePdfVisibilityInContent(baseContent, markdownTarget, hidden, title, width, height);

		if (nextContent === baseContent) return;

		if (isSplit) {
			tabManager.updateTabRawContent(tab.id, nextContent);
			return;
		}

		await invoke('save_file_content', { path: tab.path, content: nextContent });
		tabManager.setTabRawContent(tab.id, nextContent);

		const html = (await invoke('render_markdown', { content: nextContent })) as string;
		const processedInfo = processMarkdownHtml(html, tab.path);
		tabManager.updateTabContent(tab.id, processedInfo);
	}

	async function enterPdfWindowFullscreenState(container: HTMLElement) {
		const monitor = await currentMonitor();
		if (!monitor) {
			throw new Error('Unable to determine the current monitor.');
		}

		if (!activePdfWindowFullscreenState) {
			const [decorated, alwaysOnTop, maximized, position, size] = await Promise.all([
				appWindow.isDecorated(),
				appWindow.isAlwaysOnTop(),
				appWindow.isMaximized(),
				appWindow.outerPosition(),
				appWindow.innerSize(),
			]);

			activePdfWindowFullscreenState = {
				alwaysOnTop,
				decorated,
				maximized,
				position: { x: position.x, y: position.y },
				size: { width: size.width, height: size.height },
			};
		}

		if (await appWindow.isMaximized()) {
			await appWindow.unmaximize();
		}

		await appWindow.setDecorations(false);
		await appWindow.setAlwaysOnTop(true);
		await appWindow.setPosition(new PhysicalPosition(monitor.position.x, monitor.position.y));
		await appWindow.setSize(new PhysicalSize(monitor.size.width, monitor.size.height));
		await container.requestFullscreen();
		activePdfFullscreenContainer = container;
	}

	async function restorePdfWindowFullscreenState() {
		const state = activePdfWindowFullscreenState;
		activePdfWindowFullscreenState = null;
		if (!state) return;

		await appWindow.setAlwaysOnTop(state.alwaysOnTop);
		await appWindow.setDecorations(state.decorated);
		await appWindow.setPosition(new PhysicalPosition(state.position.x, state.position.y));
		await appWindow.setSize(new PhysicalSize(state.size.width, state.size.height));

		if (state.maximized) {
			await appWindow.maximize();
		}
	}

	function replaceWithPdfEmbed(image: HTMLImageElement, pdfSrc: string, originalSrc: string) {
		const doc = image.ownerDocument;
		const container = doc.createElement('div');
		container.className = 'markdown-pdf-embed';
		container.dataset.pdfSrc = pdfSrc;
		container.dataset.markdownTarget = originalSrc;

		const localPath = image.dataset.localPath;
		if (localPath) container.dataset.localPath = localPath;
		if (image.dataset.sourcepos) container.dataset.sourcepos = image.dataset.sourcepos;
		if (image.getAttribute('data-pdf-hidden') === 'true') {
			container.classList.add('markdown-pdf-collapsed');
		}

		const width = image.getAttribute('width');
		const height = image.getAttribute('height');
		if (width) container.style.width = `${width}px`;
		if (height) container.style.setProperty('--pdf-height', `${height}px`);

		const title = image.getAttribute('alt') || originalSrc.split(/[/\\]/).pop() || 'PDF';

		const toolbar = doc.createElement('div');
		toolbar.className = 'markdown-pdf-toolbar';

		const titleEl = doc.createElement('span');
		titleEl.className = 'markdown-pdf-title';
		titleEl.textContent = title;
		toolbar.appendChild(titleEl);

		const actions = doc.createElement('div');
		actions.className = 'markdown-pdf-actions';
		appendPdfToolbarActions(actions, 'Hide PDF');

		toolbar.appendChild(actions);
		container.appendChild(toolbar);

		const frame = doc.createElement('iframe');
		frame.className = 'markdown-pdf-frame';
		frame.src = pdfSrc;
		frame.title = title;
		frame.loading = 'lazy';
		frame.allowFullscreen = true;
		container.appendChild(frame);

		image.replaceWith(container);
	}

	function replacePdfLinkWithEmbed(anchor: HTMLAnchorElement, pdfSrc: string, originalSrc: string, replaceTarget: Element) {
		const doc = anchor.ownerDocument;
		const container = doc.createElement('div');
		container.className = 'markdown-pdf-embed';
		container.dataset.pdfSrc = pdfSrc;
		container.dataset.markdownTarget = originalSrc;

		const localPath = anchor.dataset.localPath;
		if (localPath) container.dataset.localPath = localPath;
		if ((replaceTarget as HTMLElement).dataset.sourcepos) {
			container.dataset.sourcepos = (replaceTarget as HTMLElement).dataset.sourcepos;
		}

		const title = anchor.textContent?.trim() || originalSrc.split(/[/\\]/).pop() || 'PDF';

		const toolbar = doc.createElement('div');
		toolbar.className = 'markdown-pdf-toolbar';

		const titleEl = doc.createElement('span');
		titleEl.className = 'markdown-pdf-title';
		titleEl.textContent = title;
		toolbar.appendChild(titleEl);

		const actions = doc.createElement('div');
		actions.className = 'markdown-pdf-actions';
		appendPdfToolbarActions(actions, 'Hide PDF');

		toolbar.appendChild(actions);
		container.appendChild(toolbar);

		const frame = doc.createElement('iframe');
		frame.className = 'markdown-pdf-frame';
		frame.src = pdfSrc;
		frame.title = title;
		frame.loading = 'lazy';
		frame.allowFullscreen = true;
		container.appendChild(frame);

		replaceTarget.replaceWith(container);
	}

	function attachPdfEmbedHandlers() {
		if (!markdownBody) return;

		for (const embed of Array.from(markdownBody.querySelectorAll('.markdown-pdf-embed'))) {
			const container = embed as HTMLElement;
			const frame = container.querySelector('iframe.markdown-pdf-frame') as HTMLIFrameElement | null;
			const toggleButton = container.querySelector('[data-pdf-action="toggle"]') as HTMLButtonElement | null;
			const fullscreenButton = container.querySelector('[data-pdf-action="fullscreen"]') as HTMLButtonElement | null;
			const openButton = container.querySelector('[data-pdf-action="open"]') as HTMLButtonElement | null;
			const copyPathButton = container.querySelector('[data-pdf-action="copy-path"]') as HTMLButtonElement | null;

			const syncToggleLabel = () => {
				if (!toggleButton) return;
				const collapsed = container.classList.contains('markdown-pdf-collapsed');
				toggleButton.textContent = collapsed ? 'Show PDF' : 'Hide PDF';
				toggleButton.setAttribute('aria-expanded', String(!collapsed));
			};

			const syncPdfActionVisibility = () => {
				const collapsed = container.classList.contains('markdown-pdf-collapsed');
				const fullscreen = document.fullscreenElement === container;

				if (toggleButton) {
					toggleButton.hidden = fullscreen;
				}

				if (fullscreenButton) {
					fullscreenButton.hidden = collapsed;
				}
			};

			if (toggleButton) {
				const oldHandler = (toggleButton as any)._pdfClickHandler;
				if (oldHandler) toggleButton.removeEventListener('click', oldHandler);

				const handler = async () => {
					const nextHidden = !container.classList.contains('markdown-pdf-collapsed');
					container.classList.toggle('markdown-pdf-collapsed');
					syncToggleLabel();
					syncPdfActionVisibility();
					scheduleScrollSyncRefresh();

					try {
						await persistPdfVisibility(container, nextHidden);
					} catch (error) {
						container.classList.toggle('markdown-pdf-collapsed');
						syncToggleLabel();
						syncPdfActionVisibility();
						scheduleScrollSyncRefresh();
						console.error('Failed to persist PDF visibility:', error);
						await askCustom(`Failed to save PDF visibility: ${error}`, { title: 'Error', kind: 'error' });
					}
				};
				toggleButton.addEventListener('click', handler);
				(toggleButton as any)._pdfClickHandler = handler;
				syncToggleLabel();
			}

			if (fullscreenButton) {
				const oldHandler = (fullscreenButton as any)._pdfClickHandler;
				if (oldHandler) fullscreenButton.removeEventListener('click', oldHandler);

				const handler = async () => {
					try {
						if (document.fullscreenElement === container) {
							await document.exitFullscreen();
						} else {
							await enterPdfWindowFullscreenState(container);
						}
						syncPdfActionVisibility();
					} catch (error) {
						if (!document.fullscreenElement) {
							await restorePdfWindowFullscreenState().catch(console.error);
						}
						console.error('Failed to open PDF in fullscreen:', error);
						await askCustom(`Failed to open PDF in fullscreen: ${error}`, { title: 'Error', kind: 'error' });
					}
				};
				fullscreenButton.addEventListener('click', handler);
				(fullscreenButton as any)._pdfClickHandler = handler;
			}

			if (openButton) {
				const oldHandler = (openButton as any)._pdfClickHandler;
				if (oldHandler) openButton.removeEventListener('click', oldHandler);

				const handler = async () => {
					const localPath = container.dataset.localPath;
					try {
						if (localPath) {
							await invoke('open_file', { path: localPath });
						} else if (container.dataset.pdfSrc) {
							await openUrl(container.dataset.pdfSrc);
						}
					} catch (error) {
						console.error('Failed to open PDF:', error);
						await askCustom(`Failed to open PDF: ${error}`, { title: 'Error', kind: 'error' });
					}
				};
				openButton.addEventListener('click', handler);
				(openButton as any)._pdfClickHandler = handler;
			}

			if (copyPathButton) {
				const oldHandler = (copyPathButton as any)._pdfClickHandler;
				if (oldHandler) copyPathButton.removeEventListener('click', oldHandler);

				const handler = () => {
					const path = container.dataset.localPath || container.dataset.pdfSrc;
					if (path) void copyPathToClipboard(path);
				};
				copyPathButton.addEventListener('click', handler);
				(copyPathButton as any)._pdfClickHandler = handler;
			}

			if (frame) {
				const oldHandler = (frame as any)._pdfLoadHandler;
				if (oldHandler) frame.removeEventListener('load', oldHandler);

				const handler = () => scheduleScrollSyncRefresh();
				frame.addEventListener('load', handler);
				(frame as any)._pdfLoadHandler = handler;
			}

			syncPdfActionVisibility();
		}
	}

	async function canCloseTab(tabId: string): Promise<boolean> {
		const tab = tabManager.tabs.find((t) => t.id === tabId);
		if (!tab || (!tab.isDirty && tab.path !== '')) return true;

		if (!tab.isDirty) return true;

		const response = await askCustom(`You have unsaved changes in "${tab.title}". Do you want to save them before closing?`, {
			title: 'Unsaved Changes',
			kind: 'warning',
			showSave: true,
		});

		if (response === 'cancel') return false;
		if (response === 'save') {
			return await saveContent();
		}

		return true; // discard
	}

	async function toggleEdit(autoSave = false) {
		await setViewMode(isEditing ? 'viewer' : 'edit', autoSave);
	}

	async function saveContent(): Promise<boolean> {
		const tab = tabManager.activeTab;
		if (!tab || (!isEditing && !isSplit)) return false;

		let targetPath = tab.path;

		if (!targetPath) {
			// Special handling for new (untitled) files
			const selected = await save({
				filters: [
					{ name: 'Markdown', extensions: ['md'] },
					{ name: 'All Files', extensions: ['*'] },
				],
			});
			if (selected) {
				targetPath = selected;
			} else {
				return false; // User cancelled save dialog
			}
		}

		try {
			await invoke('save_file_content', { path: targetPath, content: tab.rawContent });
			if (tab.path === '') {
				// We just saved an untitled tab for the first time
				tabManager.updateTabPath(tab.id, targetPath);
				saveRecentFile(targetPath);
			}
			tab.isDirty = false;
			tab.originalContent = tab.rawContent;

			// Clean up unused attachment files
			try {
				await invoke('cleanup_unused_attachments', {
					documentPath: targetPath,
					content: tab.rawContent
				});
			} catch (cleanupError) {
				// Don't fail the save operation if cleanup fails
				console.warn('Failed to cleanup attachments:', cleanupError);
			}
			return true;
		} catch (e) {
			console.error('Failed to save file', e);
			return false;
		}
	}

	async function saveContentAs(): Promise<boolean> {
		const tab = tabManager.activeTab;
		if (!tab) return false;

		const selected = await save({
			filters: [
				{ name: 'Markdown', extensions: ['md'] },
				{ name: 'All Files', extensions: ['*'] },
			],
			defaultPath: tab.path || undefined,
		});

		if (selected) {
			try {
				let contentToSave = tab.rawContent;

				if (!isEditing && !isSplit && tab.path) {
					contentToSave = await invoke<string>('read_file_content', { path: tab.path });
				}

				if (tab.path && tab.path !== selected) {
					await invoke('copy_attachments_for_save_as', {
						sourceDocumentPath: tab.path,
						targetDocumentPath: selected
					});

					contentToSave = await invoke<string>('prepare_save_as_content', {
						sourceDocumentPath: tab.path,
						targetDocumentPath: selected,
						content: contentToSave
					});
				}

				await invoke('save_file_content', { path: selected, content: contentToSave });
				const html = (await invoke('render_markdown', { content: contentToSave })) as string;
				const processedInfo = processMarkdownHtml(html, selected);

				tabManager.updateTabPath(tab.id, selected);
				tabManager.updateTabContent(tab.id, processedInfo);
				saveRecentFile(selected);
				tab.isDirty = false;
				tab.rawContent = contentToSave;
				tab.originalContent = contentToSave;

				try {
					await invoke('cleanup_unused_attachments', {
						documentPath: selected,
						content: contentToSave
					});
				} catch (cleanupError) {
					console.warn('Failed to cleanup attachments after save as:', cleanupError);
				}

				return true;
			} catch (e) {
				console.error('Failed to save file as', e);
				return false;
			}
		}
		return false;
	}

	function handleNewFile() {
		tabManager.addNewTab();
		showHome = false;
	}

	async function selectFile() {
		const selected = await open({
			multiple: false,
			filters: [
				{ name: 'Markdown', extensions: ['md', 'markdown', 'mdown', 'mkd'] },
				{ name: 'All Files', extensions: ['*'] },
			],
		});
		if (selected && typeof selected === 'string') loadMarkdown(selected);
	}

	function toggleHome() {
		showHome = !showHome;
	}

	async function closeFile() {
		if (tabManager.activeTabId) {
			if (await canCloseTab(tabManager.activeTabId)) {
				tabManager.closeTab(tabManager.activeTabId);
			}
		}
		if (liveMode && tabManager.tabs.length === 0) invoke('unwatch_file').catch(console.error);
	}

	async function openFileLocation() {
		if (currentFile) await invoke('open_file_folder', { path: currentFile });
	}

	async function toggleLiveMode() {
		liveMode = !liveMode;
		if (liveMode && currentFile && tabManager.activeTabId && !tabManager.activeTab?.isDirty) {
			await reloadTabFromDisk();
		}
	}

	function findContextMenuImage(target: EventTarget | null): HTMLImageElement | null {
		let current = target instanceof HTMLElement ? target : null;
		while (current && current !== document.body) {
			if (current instanceof HTMLImageElement) {
				return current;
			}
			current = current.parentElement;
		}
		return null;
	}

	function findContextMenuMedia(target: EventTarget | null): HTMLMediaElement | null {
		let current = target instanceof HTMLElement ? target : null;
		while (current && current !== document.body) {
			if (current instanceof HTMLVideoElement || current instanceof HTMLAudioElement) {
				return current;
			}
			current = current.parentElement;
		}
		return null;
	}

	function findContextMenuAnchor(target: EventTarget | null): HTMLAnchorElement | null {
		let current = target instanceof HTMLElement ? target : null;
		while (current && current.tagName !== 'A' && current !== document.body) {
			current = current.parentElement as HTMLElement;
		}
		return current?.tagName === 'A' ? (current as HTMLAnchorElement) : null;
	}

	function findContextMenuPdfEmbed(target: EventTarget | null): HTMLElement | null {
		let current = target instanceof HTMLElement ? target : null;
		while (current && current !== document.body) {
			if (current.classList.contains('markdown-pdf-embed')) {
				return current;
			}
			current = current.parentElement;
		}
		return null;
	}

	function resolveLocalTargetPath(rawPath: string | null, basePath = currentFile): string | null {
		if (!rawPath || !basePath) return null;
		if (rawPath.startsWith('#') || rawPath.startsWith('data:') || rawPath.match(/^[a-z]+:\/\//i)) return null;

		const pathWithoutHash = rawPath.split('#')[0].split('?')[0];
		if (!pathWithoutHash) return null;

		return resolvePath(basePath, decodeMarkdownPath(pathWithoutHash));
	}

	function findContextMenuPath(target: EventTarget | null): string | null {
		const targetImage = findContextMenuImage(target);
		if (targetImage?.dataset.localPath) return targetImage.dataset.localPath;

		const targetMedia = findContextMenuMedia(target);
		if (targetMedia?.dataset.localPath) return targetMedia.dataset.localPath;

		const targetPdf = findContextMenuPdfEmbed(target);
		if (targetPdf?.dataset.localPath) return targetPdf.dataset.localPath;
		if (targetPdf?.dataset.pdfSrc) return targetPdf.dataset.pdfSrc;

		const targetAnchor = findContextMenuAnchor(target);
		if (targetAnchor) {
			if (targetAnchor.dataset.localPath) return targetAnchor.dataset.localPath;
			return resolveLocalTargetPath(targetAnchor.getAttribute('href'));
		}

		return null;
	}

	function decodeImageDataUrl(dataUrl: string): number[] {
		const [, base64 = ''] = dataUrl.split(',', 2);
		return Array.from(Uint8Array.from(atob(base64), (char) => char.charCodeAt(0)));
	}

	async function copyPathToClipboard(path: string) {
		try {
			await navigator.clipboard.writeText(path);
		} catch (error) {
			console.error('Failed to copy path:', error);
			await askCustom(`Failed to copy path: ${error}`, { title: 'Error', kind: 'error' });
		}
	}

	async function copyImageToClipboard(image: HTMLImageElement) {
		try {
			let bytes: number[];
			const localPath = image.dataset.localPath;

			if (localPath) {
				bytes = await invoke<number[]>('read_binary_file', { path: localPath });
			} else {
				const imageSource = image.currentSrc || image.src;
				if (imageSource.startsWith('data:')) {
					bytes = decodeImageDataUrl(imageSource);
				} else {
					const response = await fetch(imageSource);
					if (!response.ok) {
						throw new Error(`Failed to fetch image: ${response.status}`);
					}
					bytes = Array.from(new Uint8Array(await response.arrayBuffer()));
				}
			}

			await writeImageBinary(bytes);
		} catch (error) {
			console.error('Failed to copy image:', error);
			await askCustom(`Failed to copy image: ${error}`, { title: 'Error', kind: 'error' });
		}
	}

	function handleContextMenu(e: MouseEvent) {
		if (mode !== 'app') return;
		e.preventDefault();

		const selection = window.getSelection();
		const hasSelection = selection ? selection.toString().length > 0 : false;
		const targetImage = findContextMenuImage(e.target);
		const targetPath = findContextMenuPath(e.target);
		const copyItems: ContextMenuItem[] = [];

		if (targetImage) {
			copyItems.push({ label: 'Copy Image', onClick: () => void copyImageToClipboard(targetImage) });
		}

		if (targetPath) {
			copyItems.push({ label: 'Copy Path', detail: targetPath, onClick: () => void copyPathToClipboard(targetPath) });
		}

		if (!copyItems.length && hasSelection) {
			copyItems.push({ label: 'Copy', onClick: () => document.execCommand('copy') });
		}

		docContextMenu = {
			show: true,
			x: e.clientX,
			y: e.clientY,
			items: [
				...copyItems,
				{ label: 'Select All', onClick: () => document.execCommand('selectAll') },
				{ separator: true },
				{ label: 'Open File Location', onClick: openFileLocation, disabled: !currentFile },
				{ label: 'Edit', onClick: () => toggleEdit() },
				{ separator: true },
				{ label: 'Close File', onClick: closeFile },
			],
		};
	}

	function handleMouseOver(event: MouseEvent) {
		if (mode !== 'app') return;
		let target = event.target as HTMLElement;
		while (target && target.tagName !== 'A' && target !== document.body) target = target.parentElement as HTMLElement;
		if (target?.tagName === 'A') {
			const anchor = target as HTMLAnchorElement;
			const tooltipText = anchor.dataset.localPath || anchor.getAttribute('href') || anchor.href;
			if (tooltipText) {
				const rect = anchor.getBoundingClientRect();
				tooltip = { show: true, text: tooltipText, x: rect.left + rect.width / 2, y: rect.top - 8 };
			}
		}
	}

	function handleMouseOut(event: MouseEvent) {
		let target = event.target as HTMLElement;
		while (target && target.tagName !== 'A' && target !== document.body) target = target.parentElement as HTMLElement;
		if (target?.tagName === 'A') tooltip.show = false;
	}

	async function handleDocumentClick(event: MouseEvent) {
		if (mode !== 'app') return;
		let target = event.target as HTMLElement;
		while (target && target.tagName !== 'A' && target !== document.body) target = target.parentElement as HTMLElement;
		if (target?.tagName === 'A') {
			const anchor = target as HTMLAnchorElement;
			const localPath = anchor.dataset.localPath;
			const localFragment = anchor.dataset.localFragment;
			const rawHref = anchor.getAttribute('href');
			if (!rawHref && !localPath) return;

			if (rawHref?.startsWith('#')) {
				event.preventDefault();
				const fragment = extractLinkFragment(rawHref);
				if (fragment) {
					if (tabManager.activeTabId && currentFile) {
						tabManager.navigate(tabManager.activeTabId, currentFile, fragment);
					}
					scrollToFragment(fragment);
				}
				return;
			}
			const localMarkdownPath = localPath && ['.md', '.markdown', '.mdown', '.mkd'].some((ext) => localPath.toLowerCase().endsWith(ext));

			if (localMarkdownPath) {
				event.preventDefault();
				await loadMarkdown(localPath, { fragment: localFragment, linkedFromTabId: tabManager.activeTabId });
				return;
			}

			if (anchor.href) {
				event.preventDefault();
				await openUrl(anchor.href);
			}
		}
	}

	let zoomLevel = $state(parseInt(localStorage.getItem('zoomLevel') || '100', 10));

	$effect(() => {
		localStorage.setItem('zoomLevel', String(zoomLevel));
	});

	function handleWheel(e: WheelEvent) {
		if (e.ctrlKey || e.metaKey) {
			if (e.deltaY < 0) {
				zoomLevel = Math.min(zoomLevel + 10, 500);
			} else {
				zoomLevel = Math.max(zoomLevel - 10, 25);
			}
		}
	}

	let debounceTimer: ReturnType<typeof setTimeout>;
	// Tabs whose preview has been rendered from the editor text at least once.
	const tabsRenderedFromRaw = new Set<string>();

	$effect(() => {
		const tab = tabManager.activeTab;
		if (tab && isSplit && tab.rawContent !== undefined) {
			// A freshly opened tab has its preview but no editor text yet; rendering that empty
			// text would blank the preview and lose the scroll position (e.g. a `#heading` link).
			if (tab.rawContent === '' && !tab.isDirty && !tabsRenderedFromRaw.has(tab.id)) return;
			tabsRenderedFromRaw.add(tab.id);

			clearTimeout(debounceTimer);
			debounceTimer = setTimeout(() => {
				invoke('render_markdown', { content: tab.rawContent })
					.then((html) => {
						const processed = processMarkdownHtml(html as string, tab.path);
						tabManager.updateTabContent(tab.id, processed);
						tick().then(renderRichContent);
					})
					.catch(console.error);
			}, 16);
		}
	});

	async function toggleSplitView(tabId: string, autoSave = false) {
		void tabId;
		await setViewMode(isSplit ? 'viewer' : 'split', autoSave);
	}

	function handleKeyDown(e: KeyboardEvent) {
		if (mode !== 'app') return;

		const cmdOrCtrl = e.ctrlKey || e.metaKey;
		const key = e.key.toLowerCase();
		const code = e.code;

		if (cmdOrCtrl && key === 'w') {
			e.preventDefault();
			closeFile();
		}
		if (e.altKey && !cmdOrCtrl && key === 'arrowleft') {
			e.preventDefault();
			handleHistoryBack();
		}
		if (e.altKey && !cmdOrCtrl && key === 'arrowright') {
			e.preventDefault();
			handleHistoryForward();
		}
		if (cmdOrCtrl && !e.shiftKey && key === 't') {
			e.preventDefault();
			tabManager.addHomeTab();
		}
		if (cmdOrCtrl && key === 'q') {
			e.preventDefault();
			import('@tauri-apps/api/window').then(({ getCurrentWindow }) => {
				getCurrentWindow().close();
			});
		}
		if (cmdOrCtrl && key === 'h') {
			e.preventDefault();
			if (tabManager.activeTabId) toggleSplitView(tabManager.activeTabId);
		}
		if (cmdOrCtrl && key === 'e') {
			e.preventDefault();
			if (!isSplit) toggleEdit(true);
		}
		if (cmdOrCtrl && key === 's') {
			if (isEditing || isSplit) {
				e.preventDefault();
				saveContent();
			}
		}

		if (cmdOrCtrl && e.shiftKey && key === 't') {
			e.preventDefault();
			handleUndoCloseTab();
		}
		if (cmdOrCtrl && code === 'Tab') {
			e.preventDefault();
			tabManager.cycleTab(e.shiftKey ? 'prev' : 'next');
		}
		if (cmdOrCtrl && (key === '=' || key === '+')) {
			e.preventDefault();
			zoomLevel = Math.min(zoomLevel + 10, 500);
		}
		if (cmdOrCtrl && key === '-') {
			e.preventDefault();
			zoomLevel = Math.max(zoomLevel - 10, 25);
		}
		if (cmdOrCtrl && key === '0') {
			e.preventDefault();
			zoomLevel = 100;
		}
	}

	function handleMouseUp(e: MouseEvent) {
		if (e.button === 3) {
			// Back
			e.preventDefault();
			handleHistoryBack();
		} else if (e.button === 4) {
			// Forward
			e.preventDefault();
			handleHistoryForward();
		}
	}

	function handleHistoryBack() {
		if (tabManager.activeTabId) {
			const location = tabManager.goBack(tabManager.activeTabId);
			if (location) {
				navigateToHistoryLocation(location);
				return;
			}

			const targetTabId = tabManager.goBackLinked(tabManager.activeTabId);
			if (targetTabId) {
				tabManager.setActive(targetTabId);
			}
		}
	}

	function handleHistoryForward() {
		if (tabManager.activeTabId) {
			const location = tabManager.goForward(tabManager.activeTabId);
			if (location) {
				navigateToHistoryLocation(location);
				return;
			}

			const targetTabId = tabManager.goForwardLinked(tabManager.activeTabId);
			if (targetTabId) {
				tabManager.setActive(targetTabId);
			}
		}
	}

	async function handleUndoCloseTab() {
		const path = tabManager.popRecentlyClosed();
		if (path) {
			await loadMarkdown(path);
		}
	}

	async function handleDetach(tabId: string) {
		if (!(await canCloseTab(tabId))) return;
		const tab = tabManager.tabs.find((t) => t.id === tabId);
		if (!tab || !tab.path) return;

		const path = tab.path;
		tabManager.closeTab(tabId);

		const label = 'window-' + Date.now();
		const { WebviewWindow } = await import('@tauri-apps/api/webviewWindow');
		const webview = new WebviewWindow(label, {
			url: 'index.html?file=' + encodeURIComponent(path),
			title: 'Markpad - ' + path.split(/[/\\]/).pop(),
			width: 1000,
			height: 800,
		});
	}

	function startDrag(e: MouseEvent, tabId: string | null) {
		if (!tabId) return;
		e.preventDefault();
		const startX = e.clientX;
		const tab = tabManager.tabs.find((t) => t.id === tabId);
		if (!tab) return;

		const startRatio = tab.splitRatio ?? 0.5;
		const containerWidth = window.innerWidth;

		const onMove = (moveEvent: MouseEvent) => {
			const deltaX = moveEvent.clientX - startX;
			const deltaRatio = deltaX / containerWidth;
			tabManager.setSplitRatio(tabId, startRatio + deltaRatio);
		};

		const onUp = () => {
			window.removeEventListener('mousemove', onMove);
			window.removeEventListener('mouseup', onUp);
			document.body.style.cursor = '';
		};

		window.addEventListener('mousemove', onMove);
		window.addEventListener('mouseup', onUp);
		document.body.style.cursor = 'col-resize';
	}

	function getSplitTransition(node: Element, { isEditing, side }: { isEditing: boolean; side: 'left' | 'right' }) {
		let shouldAnimate = false;
		let x = 0;

		if (side === 'left') {
			if (!isEditing) {
				shouldAnimate = true;
				x = -50;
			}
		} else {
			if (isEditing) {
				shouldAnimate = true;
				x = 50;
			}
		}

		if (shouldAnimate) {
			return fly(node, { x, duration: 250 });
		}
		return { duration: 0 };
	}

	onMount(() => {
		loadRecentFiles();

		// @ts-ignore
		Promise.all([import('highlight.js'), import('katex/dist/contrib/auto-render'), import('mermaid')]).then(([hljsModule, katexModule, mermaidModule]) => {
			hljs = hljsModule.default;
			renderMathInElement = katexModule.default;
			mermaid = mermaidModule.default;
		});

		let unlisteners: (() => void)[] = [];

		invoke('show_window').catch(console.error);

		const init = async () => {
			const appWindow = getCurrentWindow();
			const appMode = (await invoke('get_app_mode')) as any;

			const urlParams = new URLSearchParams(window.location.search);
			const fileParam = urlParams.get('file');
			if (fileParam) {
				const decodedPath = decodeURIComponent(fileParam);
				await loadMarkdown(decodedPath);
			}

			unlisteners.push(
				await appWindow.onFocusChanged(({ payload: focused }) => {
					isFocused = focused;
				}),
			);
			unlisteners.push(
				await listen('file-changed', (event) => {
					const changedPath = event.payload as string;
					const activeTab = tabManager.activeTab;
					if (!liveMode || !changedPath || !activeTab?.path || activeTab.isDirty) return;
					if (normalizeComparablePath(activeTab.path) !== normalizeComparablePath(changedPath)) return;
					void reloadTabFromDisk(activeTab);
				}),
			);

			unlisteners.push(
				await listen('file-path', (event) => {
					const filePath = event.payload as string;
					if (filePath) loadMarkdown(filePath);
				}),
			);
			unlisteners.push(
				await listen('menu-close-file', () => {
					closeFile();
				}),
			);
			unlisteners.push(
				await listen('menu-edit-file', () => {
					toggleEdit();
				}),
			);
			unlisteners.push(
				await listen('menu-tab-rename', async (event) => {
					const tabId = event.payload as string;
					const tab = tabManager.tabs.find((t) => t.id === tabId);
					if (!tab || !tab.path) return;

					const newName = window.prompt('Rename file:', tab.title);
					if (newName && newName !== tab.title) {
						const oldPath = tab.path;
						const newPath = oldPath.replace(/[/\\][^/\\]+$/, (m) => m.charAt(0) + newName);
						try {
							await invoke('rename_file', { oldPath, newPath });
							tabManager.renameTab(tabId, newPath);
							// Update recent files if needed
							recentFiles = recentFiles.map((f) => (f === oldPath ? newPath : f));
							localStorage.setItem('recent-files', JSON.stringify(recentFiles));
						} catch (e) {
							console.error('Failed to rename file', e);
							await askCustom(`Failed to rename file: ${e}`, { title: 'Error', kind: 'error' });
						}
					}
				}),
			);
			unlisteners.push(
				await listen('menu-tab-new', () => {
					tabManager.addNewTab();
				}),
			);
			unlisteners.push(
				await listen('menu-tab-undo', () => {
					console.log('Received menu-tab-undo event');
					handleUndoCloseTab();
				}),
			);
			unlisteners.push(
				await listen('menu-tab-close', async (event) => {
					const tabId = event.payload as string;
					if (await canCloseTab(tabId)) {
						tabManager.closeTab(tabId);
					}
				}),
			);
			unlisteners.push(
				await listen('menu-tab-close-others', (event) => {
					const tabId = event.payload as string;
					const tabsToClose = tabManager.tabs.filter((t) => t.id !== tabId).map((t) => t.id);
					tabsToClose.forEach((id) => tabManager.closeTab(id));
				}),
			);
			unlisteners.push(
				await listen('menu-tab-close-right', (event) => {
					const tabId = event.payload as string;
					const index = tabManager.tabs.findIndex((t) => t.id === tabId);
					if (index !== -1) {
						const tabsToClose = tabManager.tabs.slice(index + 1).map((t) => t.id);
						tabsToClose.forEach((id) => tabManager.closeTab(id));
					}
				}),
			);
			unlisteners.push(
				await appWindow.onCloseRequested(async (event) => {
					console.log('onCloseRequested triggered');
					const dirtyTabs = tabManager.tabs.filter((t) => t.isDirty);
					console.log('Dirty tabs:', dirtyTabs.length);
					if (dirtyTabs.length > 0) {
						console.log('Preventing default close');
						event.preventDefault();
						const response = await askCustom(`You have ${dirtyTabs.length} unsaved file(s). Do you want to save your changes?`, {
							title: 'Unsaved Changes',
							kind: 'warning',
							showSave: true,
						});

						if (response === 'save') {
							// Attempt to save all dirty tabs
							for (const tab of dirtyTabs) {
								tabManager.setActive(tab.id);
								await tick();
								const saved = await saveContent();
								if (!saved) return; // Cancelled or failed
							}
							// If all saved successfully, close the app
							appWindow.close();
						} else if (response === 'discard') {
							// Force close by removing this listener or skipping check?
							// Since we are inside the event handler, we can't easily remove "this" listener specifically
							// without refactoring how unlisteners are stored/accessed relative to this callback.
							// However, if we just want to exit, we can use exit() from rust or just appWindow.destroy()?
							// WebviewWindow.close() triggers this event again.
							// Solution: invoke a command to exit forcefully or set a flag.
							// The simplest might be to just clear the dirty flags and close.
							tabManager.tabs.forEach((t) => (t.isDirty = false));
							appWindow.close();
						}
					}
				}),
			);

			unlisteners.push(
				await appWindow.onDragDropEvent((event) => {
					if (event.payload.type === 'enter' || event.payload.type === 'over') {
						isDragging = true;
					} else if (event.payload.type === 'drop') {
						isDragging = false;

						const currentTab = tabManager.activeTab;
						// Editor is visible in both full edit mode (isEditing) and split view mode (isSplit)
						const shouldAttachFile = currentTab && (isEditing || isSplit);

						if (shouldAttachFile) {
							// Editor mode or Split view: attach files
							handleEditorFileDrop(event.payload.paths);
						} else {
							// Viewer mode: open files (default behavior)
							event.payload.paths.forEach((path) => loadMarkdown(path));
						}
					} else {
						isDragging = false;
					}
				}),
			);

			try {
				const args: string[] = await invoke('send_markdown_path');
				if (args?.length > 0) {
					await loadMarkdown(args[0]);
				}
			} catch (error) {
				console.error('Error receiving Markdown file path:', error);
			}

			mode = appMode;
		};

		init();

		return () => {
			unlisteners.forEach((u) => u());
		};
	});
</script>

<svelte:document
	onclick={handleDocumentClick}
	oncontextmenu={handleContextMenu}
	onmouseover={handleMouseOver}
	onmouseout={handleMouseOut}
	onkeydown={handleKeyDown}
	onmouseup={handleMouseUp} />

{#if mode === 'loading'}
	<TitleBar
		{isFocused}
		isScrolled={false}
		currentFile={''}
		{liveMode}
		windowTitle="Markpad"
		showHome={false}
		{zoomLevel}
		onselectFile={selectFile}
		onnewFile={handleNewFile}
		onopenFile={selectFile}
		onsaveFile={saveContent}
		onsaveFileAs={saveContentAs}
		onback={handleHistoryBack}
		onforward={handleHistoryForward}
		onexit={() => {
			appWindow.close();
		}}
		ontoggleHome={toggleHome}
		ononpenFileLocation={openFileLocation}
		oncopyFilePath={() => currentFile && void copyPathToClipboard(currentFile)}
		ontoggleLiveMode={toggleLiveMode}
		ontoggleEdit={() => toggleEdit()}
		ontoggleSplit={() => tabManager.activeTabId && toggleSplitView(tabManager.activeTabId)}
		{isEditing}
		{isSplit}
		ondetach={handleDetach}
		ontabclick={() => (showHome = false)}
		onresetZoom={() => (zoomLevel = 100)}
		{isFullWidth}
		ontoggleFullWidth={() => (isFullWidth = !isFullWidth)}
		{theme}
		onSetTheme={(t) => (theme = t)}
		onopenSettings={() => (showSettings = true)}
		oncloseTab={(id) => {
			canCloseTab(id).then((can) => {
				if (can) tabManager.closeTab(id);
			});
		}} />
	<div class="loading-screen">
		<svg class="spinner" viewBox="0 0 50 50">
			<circle class="path" cx="25" cy="25" r="20" fill="none" stroke-width="4"></circle>
		</svg>
	</div>
{:else if mode === 'installer'}
	<Installer />
{:else if mode === 'uninstall'}
	<Uninstaller />
{:else}
	<TitleBar
		{isFocused}
		{isScrolled}
		{currentFile}
		{liveMode}
		{windowTitle}
		{showHome}
		{zoomLevel}
		onselectFile={selectFile}
		onnewFile={handleNewFile}
		onopenFile={selectFile}
		onsaveFile={saveContent}
		onsaveFileAs={saveContentAs}
		onback={handleHistoryBack}
		onforward={handleHistoryForward}
		onexit={() => {
			appWindow.close();
		}}
		ontoggleHome={toggleHome}
		ononpenFileLocation={openFileLocation}
		oncopyFilePath={() => currentFile && void copyPathToClipboard(currentFile)}
		ontoggleLiveMode={toggleLiveMode}
		ontoggleEdit={() => toggleEdit()}
		ontoggleSplit={() => tabManager.activeTabId && toggleSplitView(tabManager.activeTabId)}
		{isEditing}
		{isSplit}
		ondetach={handleDetach}
		ontabclick={() => (showHome = false)}
		onresetZoom={() => (zoomLevel = 100)}
		{isScrollSynced}
		ontoggleSync={() => tabManager.activeTabId && tabManager.toggleScrollSync(tabManager.activeTabId)}
		{isFullWidth}
		ontoggleFullWidth={() => (isFullWidth = !isFullWidth)}
		{theme}
		onSetTheme={(t) => (theme = t)}
		onopenSettings={() => (showSettings = true)}
		oncloseTab={(id) => {
			canCloseTab(id).then((can) => {
				if (can) tabManager.closeTab(id);
			});
		}} />

	<Settings show={showSettings} {theme} onSetTheme={(t) => (theme = t)} onclose={() => (showSettings = false)} />

	{#if tabManager.activeTab && (tabManager.activeTab.path !== '' || tabManager.activeTab.title !== 'Recents') && !showHome}
		{#key tabManager.activeTabId}
			<div
				class="markdown-container"
				style="zoom: {isEditing && !isSplit ? 1 : zoomLevel / 100}; --code-font: {settings.codeFont}, monospace; --code-font-size: {settings.codeFontSize}px"
				onwheel={handleWheel}
				role="presentation">
				<div class="layout-container" class:split={isSplit} class:editing={isEditing}>
					<!-- Editor Pane -->
					<div
						class="pane editor-pane"
						class:active={isEditing || isSplit}
						style="flex: {isSplit ? tabManager.activeTab.splitRatio : isEditing ? 1 : 0}"
						role="presentation"
						onwheelcapture={() => setScrollSyncDriver('editor')}
						onpointerdowncapture={() => setScrollSyncDriver('editor')}
						onkeydowncapture={() => setScrollSyncDriver('editor')}
						ontouchstartcapture={() => setScrollSyncDriver('editor')}>
						{#if isEditing || isSplit}
							<Editor
								bind:this={editorComponent}
								bind:value={tabManager.activeTab.rawContent}
								language={editorLanguage}
								{theme}
								onsave={saveContent}
								bind:zoomLevel
								onnew={handleNewFile}
								onopen={selectFile}
								onclose={closeFile}
								onreveal={openFileLocation}
								ontoggleEdit={() => toggleEdit()}
								ontoggleLive={toggleLiveMode}
								ontoggleSplit={() => tabManager.activeTabId && toggleSplitView(tabManager.activeTabId)}
								onhome={() => (showHome = true)}
								onnextTab={() => tabManager.cycleTab('next')}
								onprevTab={() => tabManager.cycleTab('prev')}
								onundoClose={handleUndoCloseTab}
								onscrollsync={handleEditorScrollSync} />
						{/if}
					</div>

					<!-- Splitter -->
					{#if isSplit}
						<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
						<div class="split-bar" onmousedown={(e) => startDrag(e, tabManager.activeTabId)} role="separator" aria-orientation="vertical" tabindex="0"></div>
					{/if}

					<!-- Viewer Pane -->
					<div class="pane viewer-pane" class:active={!isEditing || isSplit} style="flex: {isSplit ? 1 - tabManager.activeTab.splitRatio : !isEditing ? 1 : 0}">
						<article
							bind:this={markdownBody}
							contenteditable="false"
							class="markdown-body {isFullWidth ? 'full-width' : ''}"
							onscroll={handleScroll}
							onwheelcapture={() => setScrollSyncDriver('viewer')}
							onpointerdowncapture={() => setScrollSyncDriver('viewer')}
							onkeydowncapture={() => setScrollSyncDriver('viewer')}
							ontouchstartcapture={() => setScrollSyncDriver('viewer')}
							tabindex="-1"
							style="outline: none; font-family: {settings.previewFont}, sans-serif; font-size: {settings.previewFontSize}px;">
						</article>
					</div>
				</div>
			</div>
		{/key}
	{:else}
		<HomePage {recentFiles} onselectFile={selectFile} onloadFile={loadMarkdown} onremoveRecentFile={removeRecentFile} onnewFile={handleNewFile} />
	{/if}

	{#if tooltip.show}
		<div class="tooltip" style="left: {tooltip.x}px; top: {tooltip.y}px;">
			{tooltip.text}
		</div>
	{/if}

	<Modal
		show={modalState.show}
		title={modalState.title}
		message={modalState.message}
		kind={modalState.kind}
		showSave={modalState.showSave}
		onconfirm={handleModalConfirm}
		onsave={handleModalSave}
		oncancel={handleModalCancel} />

	{#if isDragging && !isEditing && !isSplit}
		<div class="drag-overlay" role="presentation">
			<div class="drag-message">
				<svg
					xmlns="http://www.w3.org/2000/svg"
					width="48"
					height="48"
					viewBox="0 0 24 24"
					fill="none"
					stroke="currentColor"
					stroke-width="2"
					stroke-linecap="round"
					stroke-linejoin="round">
					<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4" />
					<polyline points="17 8 12 3 7 8" />
					<line x1="12" y1="3" x2="12" y2="15" />
				</svg>
				<span>Drop to open Markdown files</span>
			</div>
		</div>
	{/if}
{/if}

<ContextMenu {...docContextMenu} onhide={() => (docContextMenu.show = false)} />

<style>
	:root {
		--animation: cubic-bezier(0.05, 0.95, 0.05, 0.95);
		scroll-behavior: smooth !important;
		background-color: var(--color-canvas-default);
	}

	:global(body) {
		background-color: var(--color-canvas-default);
		margin: 0;
		padding: 0;
		color: var(--color-fg-default);
		overflow: hidden;
	}

	.markdown-body {
		box-sizing: border-box;
		min-width: 200px;
		margin: 0;
		padding: 50px clamp(calc(calc(50% - 390px)), 5vw, 50px);
		height: 100%;
		overflow-y: auto;
		transform: translate3d(0, 0, 0);
	}

	/* Like Obsidian's reading view, let the split preview scroll half a pane past the end so
	   the last lines can stay in sync with the editor. 50% is of the content box, which
	   excludes the 100px of vertical padding, so add 50px to land on half the pane height. */
	.layout-container.split .markdown-body::after {
		content: '';
		display: block;
		height: calc(50% + 50px);
	}

	.markdown-container :global(.markdown-body pre),
	.markdown-container :global(.markdown-body pre code),
	.markdown-container :global(.markdown-body pre tt),
	.markdown-container :global(.markdown-body code) {
		font-family: var(--code-font, Consolas, monospace) !important;
		font-size: var(--code-font-size, 14px) !important;
	}

	.markdown-body.full-width {
		padding: 50px;
		max-width: 100%;
	}

	.caret-indicator {
		position: absolute;
		height: 2px;
		background-color: #0078d4;
		width: 100%;
		left: 0;
		right: 0;
		pointer-events: none;
		z-index: 100;
		opacity: 0.8;
		transform: translateY(2px); /* visual adjustment */
	}

	/* Disable animation in split view to prevent jumpiness */
	.split-view .markdown-body {
		animation: none;
	}

	@keyframes slideIn {
		from {
			opacity: 0;
			transform: translateY(12px);
		}
		to {
			opacity: 1;
			transform: translateY(0);
		}
	}

	:global(.video-container) {
		position: relative;
		padding-bottom: 56.25%;
		height: 0;
		overflow: hidden;
		max-width: 100%;
		margin: 1em 0;
	}

	:global(.video-container iframe) {
		position: absolute;
		top: 0;
		left: 0;
		width: 100%;
		height: 100%;
		border-radius: 8px;
	}

	:global(.markdown-pdf-embed) {
		width: 100%;
		max-width: 100%;
		margin: 1em 0;
		border: 1px solid var(--color-border-default);
		border-radius: 8px;
		overflow: hidden;
		background: var(--color-canvas-subtle);
		box-sizing: border-box;
	}

	:global(.markdown-pdf-toolbar) {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 12px;
		padding: 8px 10px;
		border-bottom: 1px solid var(--color-border-default);
		background: var(--color-canvas-default);
	}

	:global(.markdown-pdf-title) {
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		color: var(--color-fg-default);
		font-size: 13px;
		font-weight: 600;
	}

	:global(.markdown-pdf-actions) {
		display: flex;
		align-items: center;
		gap: 6px;
		flex-shrink: 0;
	}

	:global(.markdown-pdf-actions button) {
		height: 26px;
		padding: 0 8px;
		border: 1px solid var(--color-border-default);
		border-radius: 4px;
		background: var(--color-canvas-default);
		color: var(--color-fg-default);
		font: inherit;
		font-size: 12px;
		cursor: pointer;
	}

	:global(.markdown-pdf-actions button:hover) {
		background: var(--color-neutral-muted);
	}

	:global(.markdown-pdf-frame) {
		display: block;
		width: 100%;
		height: var(--pdf-height, 720px);
		border: 0;
		background: var(--color-canvas-default);
	}

	:global(.markdown-pdf-collapsed .markdown-pdf-frame) {
		display: none;
	}

	:global(.markdown-pdf-embed:fullscreen) {
		width: 100%;
		height: 100%;
		max-width: none;
		margin: 0;
		border-radius: 0;
		border: none;
		background: var(--color-canvas-default);
	}

	:global(.markdown-pdf-embed:fullscreen .markdown-pdf-frame) {
		height: calc(100% - 43px);
	}

	:global(.mermaid-diagram) {
		margin: 1em 0;
		display: flex;
		justify-content: center;
		overflow-x: auto;
	}

	:global(.mermaid-diagram svg) {
		max-width: 100%;
		height: auto;
	}

	:global(.mermaid-diagram g.internal-link) {
		cursor: pointer;
	}

	:global(.mermaid-diagram g.internal-link .nodeLabel) {
		text-decoration: underline;
	}

	.tooltip {
		position: fixed;
		background: var(--color-canvas-default);
		color: var(--color-fg-default);
		padding: 6px 10px;
		border-radius: 4px;
		font-size: 12px;
		pointer-events: none;
		z-index: 10000;
		box-shadow: 0 4px 16px rgba(0, 0, 0, 0.15);
		border: 1px solid var(--color-border-default);
		font-family: var(--win-font);
		white-space: nowrap;
		max-width: 400px;
		overflow: hidden;
		text-overflow: ellipsis;
		transform: translate(-50%, -100%);
		transition: opacity 0.15s ease-out;
		opacity: 1;
	}

	.tooltip::after {
		content: '';
		position: absolute;
		bottom: -6px;
		left: 50%;
		transform: translateX(-50%);
		border-left: 6px solid transparent;
		border-right: 6px solid transparent;
		border-top: 6px solid var(--color-canvas-default);
	}

	.editor-wrapper {
		width: 100%;
		height: 100%;
		position: absolute;
		top: 0;
		left: 0;
		padding-top: 36px;
		box-sizing: border-box;
	}

	.drag-overlay {
		position: fixed;
		top: 0;
		left: 0;
		right: 0;
		bottom: 0;
		background: rgba(0, 120, 212, 0.15);
		backdrop-filter: blur(4px);
		border: 3px dashed #0078d4;
		margin: 12px;
		border-radius: 12px;
		display: flex;
		align-items: center;
		justify-content: center;
		z-index: 40000;
		pointer-events: none;
		animation: fadeIn 0.15s ease-out;
	}

	.drag-message {
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 16px;
		color: #0078d4;
		font-family: var(--win-font);
		font-weight: 500;
		font-size: 18px;
	}

	@keyframes fadeIn {
		from {
			opacity: 0;
			transform: scale(0.98);
		}
		to {
			opacity: 1;
			transform: scale(1);
		}
	}

	.loading-screen {
		position: fixed;
		top: 36px;
		left: 0;
		width: 100%;
		height: calc(100% - 36px);
		display: flex;
		align-items: center;
		justify-content: center;
		background: var(--color-canvas-default);
		z-index: 5000;
	}

	.spinner {
		animation: rotate 2s linear infinite;
		z-index: 2;
		width: 50px;
		height: 50px;
	}

	.spinner .path {
		stroke: var(--color-accent-fg);
		stroke-linecap: round;
		animation: dash 1.5s ease-in-out infinite;
	}

	@keyframes rotate {
		100% {
			transform: rotate(360deg);
		}
	}

	@keyframes dash {
		0% {
			stroke-dasharray: 1, 150;
			stroke-dashoffset: 0;
		}
		50% {
			stroke-dasharray: 90, 150;
			stroke-dashoffset: -35;
		}
		100% {
			stroke-dasharray: 90, 150;
			stroke-dashoffset: -124;
		}
	}
	/* Layout System */
	.layout-container {
		display: flex;
		width: 100%;
		height: 100%;
		position: absolute;
		top: 0;
		left: 0;
		padding-top: 36px;
		box-sizing: border-box;
		overflow: hidden;
	}

	.pane {
		display: flex;
		flex-direction: column;
		overflow: hidden;
		transition:
			flex 0.3s cubic-bezier(0.16, 1, 0.3, 1),
			transform 0.3s cubic-bezier(0.16, 1, 0.3, 1);
		min-width: 0;
	}

	.pane.editor-pane {
		background: var(--color-canvas-default);
	}

	.pane.viewer-pane {
		background: var(--color-canvas-default);
	}

	/* View Mode */
	.layout-container:not(.split):not(.editing) .editor-pane {
		width: 0 !important;
		flex: 0 !important;
		opacity: 0;
	}

	.layout-container:not(.split):not(.editing) .viewer-pane {
		width: 100%;
		flex: 1 !important;
	}

	/* Edit Mode */
	.layout-container:not(.split).editing .editor-pane {
		width: 100%;
		flex: 1 !important;
	}

	.layout-container:not(.split).editing .viewer-pane {
		width: 0 !important;
		flex: 0 !important;
		opacity: 0;
	}

	/* Split Mode Transition Logic */
	/* Editor slides in from left */
	/* Viewer slides right */

	.pane {
		height: 100%;
		position: relative;
	}

	.split-bar {
		width: 4px;
		background: var(--color-border-default);
		cursor: col-resize;
		position: relative;
		z-index: 100;
		transition: background 0.2s;
	}

	.split-bar:hover {
		background: var(--color-accent-fg);
	}

	.editor-wrapper {
		/* Legacy mapping */
		width: 100%;
		height: 100%;
	}
</style>
