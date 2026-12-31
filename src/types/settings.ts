import { z } from "zod";

export const ApiConfigSchema = z.object({
  provider: z.enum(["openai", "azure"]).default("openai"),
  openai: z
    .object({
      apiKey: z.string().optional(),
      whisperModel: z.string().default("whisper-1"),
      gptModel: z.string().default("gpt-4o-mini"),
      baseUrl: z.string().optional(), // for custom proxies
    })
    .prefault({}),
  azure: z
    .object({
      endpoint: z.string().optional(),
      apiKey: z.string().optional(),
      // Speech-to-text engine: Whisper deployment on `endpoint`, or Azure AI Speech
      transcriptionService: z.enum(["whisper", "speech"]).default("whisper"),
      // Azure OpenAI / Foundry (Whisper + GPT deployments)
      whisperDeployment: z.string().default("whisper"),
      gptDeployment: z.string().default("gpt-4o-mini"),
      apiVersion: z.string().default("2024-02-01"),
      // Azure AI Speech (Cognitive Services) — fall back to endpoint/apiKey when empty
      speechEndpoint: z.string().optional(),
      speechApiKey: z.string().optional(),
      // empty locale = auto-detect
      speechLocale: z.string().default("en-US"),
      speechApiVersion: z.string().default("2025-10-15"),
      // Stream audio while recording and show live text in the overlay
      speechLiveText: z.boolean().default(true),
    })
    .prefault({}),
  smartKeywords: z
    .object({
      enabled: z.boolean().default(false),
    })
    .prefault({}),
});

export const SettingsSchema = z.object({
  version: z.number().default(1),
  hotkey: z.string().default("Alt+Space"),
  audioDevice: z.string().optional(),
  api: ApiConfigSchema.prefault({
    provider: "openai",
    openai: {},
    azure: {},
  }),
  formatting: z
    .object({
      enabled: z.boolean().default(false),
      activeProfileId: z.string().optional(),
    })
    .prefault({}),
  general: z
    .object({
      launchAtLogin: z.boolean().default(false),
      maxRecordingSeconds: z.number().default(180),
      overlayPosition: z
        .enum(["bottom-center", "bottom-left", "bottom-right"])
        .default("bottom-center"),
    })
    .prefault({}),
});

export type Settings = z.infer<typeof SettingsSchema>;
export type ApiConfig = z.infer<typeof ApiConfigSchema>;

export const DEFAULT_SETTINGS: Settings = SettingsSchema.parse({});

/**
 * Resolves endpoint + key for the selected Azure speech-to-text engine
 * (mirrors `azure_target` in flow.rs). Speech prefers its own endpoint/key and
 * falls back to the main Azure endpoint/key.
 */
export function resolveAzureTarget(azure: ApiConfig["azure"]): {
  service: ApiConfig["azure"]["transcriptionService"];
  endpoint?: string;
  apiKey?: string;
} {
  const pick = (...values: (string | undefined)[]) =>
    values.map((v) => v?.trim()).find((v) => !!v);
  const service = azure.transcriptionService;
  if (service === "speech") {
    return {
      service,
      endpoint: pick(azure.speechEndpoint, azure.endpoint)?.replace(/\/$/, ""),
      apiKey: pick(azure.speechApiKey, azure.apiKey),
    };
  }
  return {
    service,
    endpoint: pick(azure.endpoint)?.replace(/\/$/, ""),
    apiKey: pick(azure.apiKey),
  };
}
