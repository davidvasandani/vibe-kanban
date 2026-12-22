import type {
  CreateAndStartWorkspaceRequest,
  Repo,
  UpdateRepo,
} from 'shared/types';

export const AUTOMATIC_PLACEMENT = 'automatic';
export const COORDINATOR_PLACEMENT = 'coordinator';

type PlacementFields = Pick<
  CreateAndStartWorkspaceRequest,
  'run_on_coordinator' | 'requested_worker_node_id'
>;

export function serializeWorkspacePlacement(
  selection: string
): PlacementFields {
  if (selection === COORDINATOR_PLACEMENT) {
    return {
      run_on_coordinator: true,
      requested_worker_node_id: null,
    };
  }

  return {
    run_on_coordinator: false,
    requested_worker_node_id:
      selection === AUTOMATIC_PLACEMENT ? null : selection,
  };
}

export const BYTES_PER_GIB = 1024 ** 3;

export type ResourceClassName = 'normal' | 'heavy';

export interface PlacementDemandSummary {
  resourceClass: ResourceClassName;
  /** Expected peak in GiB; only set for heavy demand. */
  peakGib: number | null;
}

/**
 * Reads the demand the scheduler stored in `placement_constraints`
 * (VAS-1460). Returns null for placements recorded before demand existed or
 * for any shape this client does not recognise, so the UI shows nothing
 * rather than guessing.
 */
export function describePlacementConstraints(
  constraints: unknown
): PlacementDemandSummary | null {
  if (!constraints || typeof constraints !== 'object') return null;
  const record = constraints as Record<string, unknown>;
  const resourceClass = record.resource_class;
  if (resourceClass === 'normal') {
    return { resourceClass, peakGib: null };
  }
  if (resourceClass === 'heavy') {
    const peak = record.expected_peak_memory_bytes;
    return {
      resourceClass,
      peakGib:
        typeof peak === 'number' && Number.isFinite(peak) && peak > 0
          ? peak / BYTES_PER_GIB
          : null,
    };
  }
  return null;
}

/** GiB with at most one decimal, without a trailing `.0`. */
export function formatGib(gib: number): string {
  return String(Math.round(gib * 10) / 10);
}

/**
 * A repo's stored peak (bytes) as the GiB text shown in settings. Keeps up
 * to three decimals; settings only send the peak back when this text was
 * edited, so display rounding never rewrites a stored value.
 */
export function peakBytesToGibInput(bytes: number | null): string {
  if (bytes === null) return '';
  const gib = bytes / BYTES_PER_GIB;
  const rounded = Math.round(gib * 1000) / 1000;
  // A tiny positive peak must not display as an invalid 0.
  return String(rounded > 0 ? rounded : Number(gib.toPrecision(6)));
}

/**
 * Parses the settings GiB field. Empty means "use the default" (null);
 * anything that is not a positive finite number is invalid.
 */
export function parseGibInput(
  text: string
): { ok: true; bytes: number | null } | { ok: false } {
  const trimmed = text.trim();
  if (trimmed === '') return { ok: true, bytes: null };
  const gib = Number(trimmed);
  if (!Number.isFinite(gib) || gib <= 0) return { ok: false };
  // Validate the converted value: a huge input overflows to Infinity (which
  // JSON would send as null, clearing the peak) and a tiny one rounds to 0.
  const bytes = Math.round(gib * BYTES_PER_GIB);
  if (!Number.isSafeInteger(bytes) || bytes <= 0) return { ok: false };
  return { ok: true, bytes };
}

/**
 * Whether the backend saved the resource fields this update sent. A backend
 * that predates resource classes ignores them and omits them from its reply.
 */
export function resourceSettingsSaved(
  sent: UpdateRepo,
  saved: Partial<Repo>
): boolean {
  if (
    sent.resource_class !== undefined &&
    saved.resource_class !== sent.resource_class
  ) {
    return false;
  }
  if (
    sent.expected_peak_memory_bytes !== undefined &&
    (saved.expected_peak_memory_bytes ?? null) !==
      sent.expected_peak_memory_bytes
  ) {
    return false;
  }
  return true;
}
