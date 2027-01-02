import rawLanding from './locales/landing.json';

export type Locale = 'ar' | 'zh' | 'en' | 'fr' | 'ru' | 'es';
export type TextDirection = 'ltr' | 'rtl';
export type OsKey = 'macos' | 'windows' | 'linux';
type FeatureCopy = { title: string; detail: string };
type SectionCopy = { badge: string; title: string; body: string; features: FeatureCopy[] };
type InstallOptionCopy = {
	label: string;
	title: string;
	body: string;
	primaryLabel: string;
	href?: string;
	download?: string;
	command?: string;
	commandLabel?: string;
	note: string;
	steps: [string, string, string];
};
type Five = [string, string, string, string, string];
type ComposerTurn = { user: string; reply: string; note: string };
type RoutineCopy = { when: string; what: string };
/** Strings for the live product scenes stitched along the landing thread. */
type DemoCopy = {
	composer: {
		status: string;
		placeholder: string;
		turns: [ComposerTurn, ComposerTurn];
	};
	memory: {
		kinds: Five;
		items: Five;
		revised: string;
		source: string;
		updated: string;
		linked: string;
	};
	action: {
		browser: string;
		summary: string;
		goal: string;
		agents: [string, string, string];
		routines: [RoutineCopy, RoutineCopy];
		next: string;
	};
	control: {
		machine: string;
		items: [string, string, string];
		model: string;
		stays: string;
	};
};
export type LandingCopy = {
	meta: { title: string; description: string };
	nav: {
		memory: string;
		action: string;
		control: string;
		surfaces: string;
		install: string;
		docs: string;
	};
	language: { label: string };
	hero: {
		badge: string;
		title: [string, string, string];
		body: string;
		primary: string;
		secondary: string;
		facts: [string, string, string];
	};
	pillars: [FeatureCopy, FeatureCopy, FeatureCopy];
	memory: SectionCopy;
	memoryLink: string;
	memoryPreview: string;
	previewLabel: string;
	action: SectionCopy;
	control: SectionCopy;
	dataNote: string;
	privacyLink: string;
	sourceLink: string;
	surfaces: {
		badge: string;
		title: string;
		body: string;
		items: { title: string; detail: string; linkLabel: string; status?: string }[];
	};
	install: {
		badge: string;
		title: string;
		body: string;
		requirements: string;
		detected: string;
		osLabel: string;
		copy: string;
		copied: string;
		copyFailed: string;
		copyAria: string;
		options: Record<OsKey, InstallOptionCopy>;
	};
	faqTitle: string;
	faq: FeatureCopy[];
	final: { title: string; body: string; install: string; docs: string };
	demo: DemoCopy;
};

export const fallbackLocale: Locale = 'en';
export const localeOrder: Locale[] = ['en', 'zh', 'es', 'fr', 'ru', 'ar'];
export const localeMeta: Record<
	Locale,
	{ label: string; nativeName: string; htmlLang: string; dir: TextDirection }
> = {
	en: { label: 'English', nativeName: 'English', htmlLang: 'en', dir: 'ltr' },
	zh: { label: 'Chinese', nativeName: '中文', htmlLang: 'zh-CN', dir: 'ltr' },
	es: { label: 'Spanish', nativeName: 'Español', htmlLang: 'es', dir: 'ltr' },
	fr: { label: 'French', nativeName: 'Français', htmlLang: 'fr', dir: 'ltr' },
	ru: { label: 'Russian', nativeName: 'Русский', htmlLang: 'ru', dir: 'ltr' },
	ar: { label: 'Arabic', nativeName: 'العربية', htmlLang: 'ar', dir: 'rtl' }
};

const releaseDownload = 'https://github.com/ldclabs/anda-bot/releases/latest/download';
const installTargets: Record<OsKey, Partial<InstallOptionCopy>> = {
	macos: {
		href: `${releaseDownload}/Anda-mac-arm64.dmg`,
		download: 'Anda-mac-arm64.dmg',
		command: 'brew install --cask ldclabs/tap/anda-desktop',
		commandLabel: 'Homebrew'
	},
	windows: {
		href: `${releaseDownload}/Anda-win-x64.exe`,
		download: 'Anda-win-x64.exe'
	},
	linux: {
		command:
			'curl -fsSL https://raw.githubusercontent.com/ldclabs/anda-bot/main/scripts/install.sh | sh'
	}
};

export const landingCopy = Object.fromEntries(
	(Object.entries(rawLanding) as unknown as [Locale, LandingCopy][]).map(([locale, copy]) => [
		locale,
		{
			...copy,
			install: {
				...copy.install,
				options: {
					macos: { ...copy.install.options.macos, ...installTargets.macos },
					windows: { ...copy.install.options.windows, ...installTargets.windows },
					linux: { ...copy.install.options.linux, ...installTargets.linux }
				}
			}
		}
	])
) as Record<Locale, LandingCopy>;

export function isLocale(value: string | null | undefined): value is Locale {
	return Boolean(value && Object.hasOwn(localeMeta, value));
}
export function detectLocale(languages: readonly string[]): Locale {
	for (const language of languages) {
		const base = language.toLowerCase().split('-')[0];
		if (isLocale(base)) return base;
	}
	return fallbackLocale;
}
