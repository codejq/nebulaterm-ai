import React, { useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Download, X, RefreshCw, CheckCircle2, AlertTriangle } from 'lucide-react';

export interface UpdateInfo {
  current_version: string;
  latest_version: string;
  update_available: boolean;
  release_url: string;
  release_notes: string;
  asset_name: string | null;
  asset_url: string | null;
  asset_sha256: string | null;
  can_self_update: boolean;
  install_dir: string;
}

interface UpdateNotifierProps {
  /** Increment to run a manual check (shows "up to date" / errors too). */
  manualCheckToken?: number;
}

export const DISMISSED_UPDATE_KEY = 'nebula_update_dismissed';
const FIRST_CHECK_DELAY_MS = 5000;
const CHECK_INTERVAL_MS = 6 * 60 * 60 * 1000;

/** Snapshot of everything the app saved in the webview, backed up before installing an update. */
export function snapshotLocalStorage(): string {
  const data: Record<string, string> = {};
  for (let i = 0; i < localStorage.length; i++) {
    const key = localStorage.key(i);
    if (key && key.startsWith('nebula_')) {
      const value = localStorage.getItem(key);
      if (value !== null) data[key] = value;
    }
  }
  return JSON.stringify(data);
}

type Phase = 'idle' | 'checking' | 'available' | 'uptodate' | 'installing' | 'error';

const UpdateNotifier: React.FC<UpdateNotifierProps> = ({ manualCheckToken = 0 }) => {
  const [phase, setPhase] = useState<Phase>('idle');
  const [info, setInfo] = useState<UpdateInfo | null>(null);
  const [message, setMessage] = useState('');
  const busyRef = useRef(false);

  const runCheck = useCallback(async (manual: boolean) => {
    if (busyRef.current) return;
    busyRef.current = true;
    if (manual) setPhase('checking');
    try {
      const result = await invoke<UpdateInfo>('check_for_update');
      if (!result) {
        if (manual) setPhase('idle');
        return;
      }
      setInfo(result);
      if (result.update_available) {
        const dismissed = localStorage.getItem(DISMISSED_UPDATE_KEY);
        if (manual || dismissed !== result.latest_version) {
          setPhase('available');
        }
      } else if (manual) {
        setPhase('uptodate');
        setMessage(`You're on the latest version (${result.current_version}).`);
      }
    } catch (error) {
      // Automatic checks fail silently (e.g. offline); manual checks report the problem.
      if (manual) {
        setPhase('error');
        setMessage(String(error));
      }
    } finally {
      busyRef.current = false;
    }
  }, []);

  // Automatic checks: shortly after startup, then periodically.
  useEffect(() => {
    const first = setTimeout(() => runCheck(false), FIRST_CHECK_DELAY_MS);
    const interval = setInterval(() => runCheck(false), CHECK_INTERVAL_MS);
    return () => {
      clearTimeout(first);
      clearInterval(interval);
    };
  }, [runCheck]);

  useEffect(() => {
    if (manualCheckToken > 0) runCheck(true);
  }, [manualCheckToken, runCheck]);

  const handleLater = () => {
    if (info?.latest_version) localStorage.setItem(DISMISSED_UPDATE_KEY, info.latest_version);
    setPhase('idle');
  };

  const handleOpenRelease = async () => {
    if (!info) return;
    try {
      await invoke('open_release_page', { url: info.release_url });
    } catch (error) {
      setPhase('error');
      setMessage(String(error));
    }
  };

  const handleInstall = async () => {
    if (!info?.asset_url || !info.asset_name) return;
    setPhase('installing');
    setMessage('Backing up your data and downloading the update...');
    try {
      const result = await invoke<string>('install_update', {
        assetUrl: info.asset_url,
        assetName: info.asset_name,
        assetSha256: info.asset_sha256,
        localStorageSnapshot: snapshotLocalStorage(),
      });
      setMessage(result || 'Installing update. NebulaTerm AI will restart automatically.');
    } catch (error) {
      setPhase('error');
      setMessage(String(error));
    }
  };

  if (phase === 'idle') return null;

  return (
    <div
      role="status"
      className="fixed bottom-4 right-4 z-50 w-96 max-w-[calc(100vw-2rem)] bg-gray-900 border border-gray-700 rounded-xl shadow-2xl p-4 text-sm text-gray-200"
    >
      <div className="flex items-start gap-3">
        <div className="mt-0.5">
          {phase === 'available' && <Download className="w-5 h-5 text-indigo-400" />}
          {(phase === 'checking' || phase === 'installing') && (
            <RefreshCw className="w-5 h-5 text-indigo-400 animate-spin" />
          )}
          {phase === 'uptodate' && <CheckCircle2 className="w-5 h-5 text-green-400" />}
          {phase === 'error' && <AlertTriangle className="w-5 h-5 text-red-400" />}
        </div>
        <div className="flex-1 min-w-0">
          {phase === 'checking' && <p>Checking for updates...</p>}

          {phase === 'available' && info && (
            <>
              <p className="font-semibold text-white">
                NebulaTerm AI {info.latest_version} is available
              </p>
              <p className="text-gray-400 mt-1">You have {info.current_version}.</p>
              {info.can_self_update ? (
                <p className="text-gray-400 mt-1 break-all">
                  Updates in place at <span className="text-gray-300">{info.install_dir}</span>.
                  Your servers, keys and settings are backed up first and never overwritten.
                </p>
              ) : (
                <p className="text-gray-400 mt-1">Download the new version from the release page.</p>
              )}
              <div className="flex gap-2 mt-3">
                {info.can_self_update ? (
                  <button
                    onClick={handleInstall}
                    className="px-3 py-1.5 rounded-md bg-indigo-600 hover:bg-indigo-500 text-white font-medium"
                  >
                    Update now
                  </button>
                ) : (
                  <button
                    onClick={handleOpenRelease}
                    className="px-3 py-1.5 rounded-md bg-indigo-600 hover:bg-indigo-500 text-white font-medium"
                  >
                    Download
                  </button>
                )}
                <button
                  onClick={handleLater}
                  className="px-3 py-1.5 rounded-md bg-gray-800 hover:bg-gray-700 text-gray-200"
                >
                  Later
                </button>
              </div>
            </>
          )}

          {(phase === 'installing' || phase === 'uptodate' || phase === 'error') && (
            <p className="break-words">{message}</p>
          )}
        </div>
        {phase !== 'installing' && (
          <button
            aria-label="Close update notification"
            onClick={phase === 'available' ? handleLater : () => setPhase('idle')}
            className="text-gray-500 hover:text-white"
          >
            <X className="w-4 h-4" />
          </button>
        )}
      </div>
    </div>
  );
};

export default UpdateNotifier;
