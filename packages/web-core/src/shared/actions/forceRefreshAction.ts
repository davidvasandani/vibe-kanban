import { ArrowsClockwiseIcon } from '@phosphor-icons/react';
import {
  ActionTargetType,
  type GlobalActionDefinition,
} from '@/shared/types/actions';

export const FORCE_REFRESH_EVENT = 'vk:force-refresh';

export const forceRefreshAction = {
  id: 'force-refresh',
  label: 'Force Refresh',
  keywords: ['reload', 'refresh', 'investigate'],
  icon: ArrowsClockwiseIcon,
  requiresTarget: ActionTargetType.NONE,
  isVisible: (ctx) => ctx.appRuntime === 'local',
  getTooltip: () => 'Reload this view and start a VK investigation',
  execute: () => {
    window.dispatchEvent(new Event(FORCE_REFRESH_EVENT));
  },
} satisfies GlobalActionDefinition;
