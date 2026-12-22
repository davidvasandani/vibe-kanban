import { describe, expect, it } from 'vitest';
import {
  AUTOMATIC_PLACEMENT,
  BYTES_PER_GIB,
  COORDINATOR_PLACEMENT,
  describePlacementConstraints,
  parseGibInput,
  peakBytesToGibInput,
  resourceSettingsSaved,
  serializeWorkspacePlacement,
} from './workspacePlacement';
import { RepoResourceClass } from 'shared/types';

describe('serializeWorkspacePlacement', () => {
  it('keeps automatic placement distinct from coordinator placement', () => {
    expect(serializeWorkspacePlacement(AUTOMATIC_PLACEMENT)).toEqual({
      run_on_coordinator: false,
      requested_worker_node_id: null,
    });
    expect(serializeWorkspacePlacement(COORDINATOR_PLACEMENT)).toEqual({
      run_on_coordinator: true,
      requested_worker_node_id: null,
    });
  });

  it('serializes a worker selection as an explicit worker override', () => {
    expect(serializeWorkspacePlacement('worker-id')).toEqual({
      run_on_coordinator: false,
      requested_worker_node_id: 'worker-id',
    });
  });
});

describe('describePlacementConstraints', () => {
  it('reads heavy demand with its peak and normal demand', () => {
    expect(
      describePlacementConstraints({
        resource_class: 'heavy',
        expected_peak_memory_bytes: 12 * BYTES_PER_GIB,
      })
    ).toEqual({ resourceClass: 'heavy', peakGib: 12 });
    expect(describePlacementConstraints({ resource_class: 'heavy' })).toEqual({
      resourceClass: 'heavy',
      peakGib: null,
    });
    expect(describePlacementConstraints({ resource_class: 'normal' })).toEqual({
      resourceClass: 'normal',
      peakGib: null,
    });
  });

  it('returns null for placements recorded without demand', () => {
    expect(describePlacementConstraints(null)).toBeNull();
    expect(describePlacementConstraints({})).toBeNull();
    expect(describePlacementConstraints({ resource_class: 'huge' })).toBeNull();
    expect(describePlacementConstraints('heavy')).toBeNull();
  });
});

describe('peak GiB settings field', () => {
  it('round-trips bytes and GiB text', () => {
    expect(peakBytesToGibInput(null)).toBe('');
    expect(peakBytesToGibInput(10 * BYTES_PER_GIB)).toBe('10');
    expect(peakBytesToGibInput(1.5 * BYTES_PER_GIB)).toBe('1.5');
    expect(peakBytesToGibInput(10.25 * BYTES_PER_GIB)).toBe('10.25');
    expect(parseGibInput(peakBytesToGibInput(256 * 1024))).toMatchObject({
      ok: true,
    });
    expect(parseGibInput(' ')).toEqual({ ok: true, bytes: null });
    expect(parseGibInput('12')).toEqual({
      ok: true,
      bytes: 12 * BYTES_PER_GIB,
    });
  });

  it('rejects non-positive and non-numeric input', () => {
    for (const bad of ['0', '-3', 'abc', 'Infinity', '1e300', '1e-12']) {
      expect(parseGibInput(bad)).toEqual({ ok: false });
    }
  });
});

describe('resourceSettingsSaved', () => {
  it('flags a backend that ignored the resource fields', () => {
    const sent = {
      resource_class: RepoResourceClass.heavy,
      expected_peak_memory_bytes: 12 * BYTES_PER_GIB,
    };
    // An older backend replies without the fields at all.
    expect(resourceSettingsSaved(sent, {})).toBe(false);
    expect(
      resourceSettingsSaved(sent, {
        resource_class: RepoResourceClass.heavy,
        expected_peak_memory_bytes: 12 * BYTES_PER_GIB,
      })
    ).toBe(true);
  });

  it('accepts updates that did not touch the resource fields', () => {
    expect(resourceSettingsSaved({ setup_script: 'x' }, {})).toBe(true);
    expect(
      resourceSettingsSaved(
        { expected_peak_memory_bytes: null },
        { expected_peak_memory_bytes: null }
      )
    ).toBe(true);
  });
});
