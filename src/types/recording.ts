export type RecordingPhase =
  | "IDLE"
  | "RECORDING"
  | "PROCESSING"
  | "SUCCESS"
  | "ERROR";

export interface RecordingState {
  phase: RecordingPhase;
  audioLevel: number; // 0-1 normalized RMS
  recordingStartedAt: number | null; // epoch ms
  durationSecs: number;
  lastTranscription: string | null;
  error: string | null;
  charCount: number;
  processingLabel: string;
  /** Live transcription (Azure Speech streaming): finalised and in-progress text */
  liveCommitted: string;
  liveInterim: string;
  /** True once a live session has started for the current recording */
  liveActive: boolean;
}

export interface RecordingStore extends RecordingState {
  startRecording: () => void;
  setProcessing: (label?: string) => void;
  setSuccess: (text: string) => void;
  setError: (message: string) => void;
  reset: () => void;
  setAudioLevel: (level: number) => void;
  setDuration: (secs: number) => void;
  setLiveTranscript: (committed: string, interim: string) => void;
}

export const INITIAL_RECORDING_STATE: RecordingState = {
  phase: "IDLE",
  audioLevel: 0,
  recordingStartedAt: null,
  durationSecs: 0,
  lastTranscription: null,
  error: null,
  charCount: 0,
  processingLabel: "Transcribing",
  liveCommitted: "",
  liveInterim: "",
  liveActive: false,
};
