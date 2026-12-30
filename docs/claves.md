# Cómo obtener las claves

Ritmo no incluye claves. La de Gemini se pega en **Preferencias → Claves** y se guarda en el llavero de este Mac. PixelPay no pide clave: entra con la misma cuenta de Google. No las subas al repositorio, no las pegues en un chat y no las compartas.

Si pierdes la clave de Gemini, créala de nuevo y pulsa **Quitar** en Ritmo antes de guardar la nueva.

## Gemini

Sirve para el resumen del día y las sugerencias. Ritmo la envía solo a la API de Gemini.

1. Entra en [Google AI Studio](https://aistudio.google.com/apikey) con la cuenta de Google que quieras usar.
2. Pulsa **Create API key**.
3. Elige un proyecto de Google Cloud o crea uno nuevo. El uso de la clave cuenta en la cuota de ese proyecto.
4. Copia la clave. Suele empezar por `AIza`.
5. En Ritmo, pégala en **Claves → Gemini** y pulsa **Guardar**.
6. En **Cuenta**, activa **Gemini**.

Puedes volver a ver la clave en AI Studio. Si dejas de usarla, bórrala allí y quítala también en Ritmo.

## PixelPay

Sirve para las tareas de Desarrollo, los cumpleaños y las ausencias del Directorio, y el fichaje del pomodoro.

1. Entra en Ritmo con la cuenta de Google de la empresa.
2. Ritmo pide el `id_token` de Google y lo envía a `POST /ritmo/session` del sitio.
3. El sitio devuelve un token de dispositivo y la config pública de Reverb. Ritmo guarda el token en el llavero, servicio `app.ritmo.desktop`.
4. En **Preferencias → Cuenta** verás si PixelPay quedó conectado. Los avisos del admin llegan por Reverb como notificaciones nativas.

En local el sitio es `https://website.test`. Cámbialo con la variable `RITMO_SITE_URL` o con la preferencia `siteUrl`. Cerrar la sesión de Google revoca el dispositivo.

No hace falta una clave de ClickUp ni de Factorial.
