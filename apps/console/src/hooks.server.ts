import { caThemeHandle, createErrorHandler } from '@codeatlasdev/ui/kit';
import { theme } from '$lib/theme';

export const handle = caThemeHandle(theme);
export const handleError = createErrorHandler();
