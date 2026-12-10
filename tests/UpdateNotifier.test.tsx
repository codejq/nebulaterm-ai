import React from 'react';
import { render, screen, fireEvent, waitFor, act } from '@testing-library/react';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import UpdateNotifier, { DISMISSED_UPDATE_KEY, snapshotLocalStorage } from '../components/UpdateNotifier';
import { invoke } from '@tauri-apps/api/core';

const updateInfo = (overrides = {}) => ({
  current_version: '1.0.24',
  latest_version: '1.0.25',
  update_available: true,
  release_url: 'https://github.com/codejq/nebulaterm-ai/releases/tag/v1.0.25',
  release_notes: '',
  asset_name: 'NebulaTerm-AI_1.0.25_x64-setup.exe',
  asset_url: 'https://github.com/codejq/nebulaterm-ai/releases/download/v1.0.25/NebulaTerm-AI_1.0.25_x64-setup.exe',
  asset_sha256: 'abc',
  can_self_update: true,
  install_dir: 'C:\\Users\\me\\AppData\\Local\\NebulaTerm-AI',
  ...overrides,
});

beforeEach(() => {
  vi.clearAllMocks();
  localStorage.clear();
  vi.spyOn(console, 'error').mockImplementation(() => {});
});

afterEach(() => {
  vi.useRealTimers();
});

describe('UpdateNotifier', () => {
  it('checks automatically after startup and shows the install directory', async () => {
    vi.useFakeTimers();
    (invoke as any).mockResolvedValue(updateInfo());
    render(<UpdateNotifier />);

    expect(invoke).not.toHaveBeenCalled();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });

    expect(invoke).toHaveBeenCalledWith('check_for_update');
    expect(screen.getByText('NebulaTerm AI 1.0.25 is available')).toBeInTheDocument();
    expect(screen.getByText('C:\\Users\\me\\AppData\\Local\\NebulaTerm-AI')).toBeInTheDocument();
  });

  it('stays hidden for a version the user dismissed', async () => {
    vi.useFakeTimers();
    localStorage.setItem(DISMISSED_UPDATE_KEY, '1.0.25');
    (invoke as any).mockResolvedValue(updateInfo());
    render(<UpdateNotifier />);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });
    expect(screen.queryByText(/is available/)).not.toBeInTheDocument();
  });

  it('manual check reports when already up to date', async () => {
    (invoke as any).mockResolvedValue(updateInfo({ update_available: false, latest_version: '1.0.24' }));
    render(<UpdateNotifier manualCheckToken={1} />);
    await waitFor(() => {
      expect(screen.getByText(/latest version \(1\.0\.24\)/)).toBeInTheDocument();
    });
  });

  it('installs with a backup snapshot of saved data', async () => {
    localStorage.setItem('nebula_servers', '[{"id":"1"}]');
    localStorage.setItem('unrelated', 'x');
    (invoke as any).mockImplementation((cmd: string) => {
      if (cmd === 'check_for_update') return Promise.resolve(updateInfo());
      if (cmd === 'install_update') return Promise.resolve('Installing');
      return Promise.resolve(undefined);
    });
    render(<UpdateNotifier manualCheckToken={1} />);
    fireEvent.click(await screen.findByText('Update now'));

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith('install_update', expect.objectContaining({
        assetName: 'NebulaTerm-AI_1.0.25_x64-setup.exe',
        assetSha256: 'abc',
      }));
    });
    const call = (invoke as any).mock.calls.find((c: any[]) => c[0] === 'install_update');
    const snapshot = JSON.parse(call[1].localStorageSnapshot);
    expect(snapshot).toEqual({ nebula_servers: '[{"id":"1"}]' });
  });

  it('offers the release page when self-update is not possible', async () => {
    (invoke as any).mockImplementation((cmd: string) => {
      if (cmd === 'check_for_update') return Promise.resolve(updateInfo({ can_self_update: false }));
      return Promise.resolve(undefined);
    });
    render(<UpdateNotifier manualCheckToken={1} />);
    fireEvent.click(await screen.findByText('Download'));
    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith('open_release_page', {
        url: 'https://github.com/codejq/nebulaterm-ai/releases/tag/v1.0.25',
      });
    });
  });

  it('snapshot only includes app keys', () => {
    localStorage.setItem('nebula_settings', '{}');
    localStorage.setItem('other', '1');
    expect(JSON.parse(snapshotLocalStorage())).toEqual({ nebula_settings: '{}' });
  });
});
