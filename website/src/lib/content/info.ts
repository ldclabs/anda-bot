import type { Locale } from './landing';
import rawInfo from './locales/info.json';

export type InfoPageKind = 'privacy' | 'terms' | 'support';

export type InfoItemCopy = {
	title: string;
	detail: string;
};

export type InfoSectionCopy = {
	title: string;
	body?: string[];
	items?: InfoItemCopy[];
};

export type InfoActionCopy = {
	label: string;
	href: string;
};

export type InfoPageCopy = {
	meta: {
		title: string;
		description: string;
	};
	eyebrow: string;
	title: string;
	intro: string;
	updated: string;
	sections: InfoSectionCopy[];
	actions?: InfoActionCopy[];
};

export type InfoLocaleCopy = {
	common: {
		home: string;
		docs: string;
		github: string;
		privacy: string;
		terms: string;
		support: string;
		languageLabel: string;
		updatedLabel: string;
		navigationLabel: string;
		moreLinks: string;
	};
	pages: Record<InfoPageKind, InfoPageCopy>;
};

export const infoCopy = rawInfo as Record<Locale, InfoLocaleCopy>;
