# Interface glossary

Every language is translated from `en.json`. A term below is written the same way on every
screen; a new string takes the word from here, not a synonym. Variables in emails stay in
English (`{{name}}`, `{{unsubscribe}}`): the code knows only the English and Russian names.
Only the fallback after the bar is translated: `{{name|there}}` → `{{name|zusammen}}`.

Address: German `Sie`, French `vous`, Czech `vy` (vykání); Dutch `je`, Spanish `tú`,
Italian `tu`, Polish second person without pronouns, Brazilian Portuguese `você`.
The brand `mailrust` is never translated or capitalised. Plan names (`Business`, `Free`)
and protocol names (IMAP, SMTP, SPF, DKIM, DMARC, BIMI, PTR, MX, OAuth, SSO, PGP, TOTP,
API, MCP, webhook in code) stay as they are.

| en | de | nl | fr | es | it | pl | pt (BR) | cs |
|---|---|---|---|---|---|---|---|---|
| mailbox | Postfach | mailbox | boîte mail | buzón | casella | skrzynka | caixa de correio | schránka |
| inbox | Posteingang | inbox | boîte de réception | bandeja de entrada | posta in arrivo | odebrane | caixa de entrada | doručená pošta |
| email (a message) | E-Mail | e-mail | e-mail | correo | email | wiadomość | e-mail | e-mail |
| compose | Verfassen | opstellen | rédiger | redactar | scrivi | napisz | escrever | napsat |
| draft | Entwurf | concept | brouillon | borrador | bozza | wersja robocza | rascunho | koncept |
| sent | Gesendet | verzonden | envoyés | enviados | inviata | wysłane | enviados | odeslané |
| spam | Spam | spam | spam | spam | spam | spam | spam | spam |
| trash | Papierkorb | prullenbak | corbeille | papelera | cestino | kosz | lixeira | koš |
| archive | Archiv | archief | archives | archivo | archivio | archiwum | arquivo | archiv |
| flagged | Markiert | gemarkeerd | suivis | destacados | speciali | oznaczone | sinalizados | označené |
| label | Label | label | libellé | etiqueta | etichetta | etykieta | marcador | štítek |
| folder | Ordner | map | dossier | carpeta | cartella | folder | pasta | složka |
| thread | Konversation | gesprek | conversation | conversación | conversazione | wątek | conversa | konverzace |
| rule | Regel | regel | règle | regla | regola | reguła | regra | pravidlo |
| snooze | Zurückstellen | uitstellen | mettre en attente | posponer | posticipa | odłóż | adiar | odložit |
| reply snippet | Textbaustein | tekstfragment | réponse type | respuesta rápida | risposta rapida | szablon odpowiedzi | resposta pronta | šablona odpovědi |
| shared inbox / team | Team | team | équipe | equipo | team | zespół | equipe | tým |
| assistant (AI) | Assistent | assistent | assistant | asistente | assistente | asystent | assistente | asistent |
| agent | Agent | agent | agent | agente | agente | agent | agente | agent |
| newsletter | Newsletter | nieuwsbrief | newsletter | boletín | newsletter | newsletter | newsletter | newsletter |
| list (mailing) | Liste | lijst | liste | lista | lista | lista | lista | seznam |
| subscriber | Abonnent | abonnee | abonné | suscriptor | iscritto | subskrybent | assinante | odběratel |
| issue (of a newsletter) | Ausgabe | editie | numéro | edición | numero | wydanie | edição | vydání |
| sequence | Sequenz | reeks | séquence | secuencia | sequenza | sekwencja | sequência | sekvence |
| campaign | Kampagne | campagne | campagne | campaña | campagna | kampania | campanha | kampaň |
| step | Schritt | stap | étape | paso | passaggio | krok | etapa | krok |
| prospect, recipient (of a sequence) | Empfänger | ontvanger | destinataire | destinatario | destinatario | odbiorca | destinatário | adresát |
| booking page | Buchungsseite | boekingspagina | page de réservation | página de reservas | pagina di prenotazione | strona rezerwacji | página de agendamento | rezervační stránka |
| meeting | Termin | afspraak | rendez-vous | reunión | riunione | spotkanie | reunião | schůzka |
| calendar | Kalender | agenda | agenda | calendario | calendario | kalendarz | agenda | kalendář |
| task | Aufgabe | taak | tâche | tarea | attività | zadanie | tarefa | úkol |
| contact | Kontakt | contact | contact | contacto | contatto | kontakt | contato | kontakt |
| deliverability | Zustellbarkeit | bezorgbaarheid | délivrabilité | entregabilidad | recapito | dostarczalność | entregabilidade | doručitelnost |
| warm-up | Aufwärmen | opwarmen | préchauffage | calentamiento | riscaldamento | rozgrzewanie | aquecimento | zahřívání |
| blocklist | Sperrliste | blokkeerlijst | liste de blocage | lista de bloqueo | blocklist | czarna lista | lista de bloqueio | blokovací seznam |
| unsubscribe | abmelden | afmelden | se désabonner | darse de baja | annulla iscrizione | wypisz się | cancelar inscrição | odhlásit odběr |
| analytics | Statistik | statistieken | statistiques | estadísticas | statistiche | statystyki | estatísticas | statistiky |
| admin console | Verwaltung | beheer | administration | administración | amministrazione | administracja | administração | správa |
| license | Lizenz | licentie | licence | licencia | licenza | licencja | licença | licence |
| hosting provider | Hoster | hostingprovider | hébergeur | proveedor de hosting | provider di hosting | dostawca hostingu | provedor de hospedagem | poskytovatel hostingu |
| brand | Marke | merk | marque | marca | marchio | marka | marca | značka |
| settings | Einstellungen | instellingen | paramètres | ajustes | impostazioni | ustawienia | configurações | nastavení |
| sign in / sign out | anmelden / abmelden | inloggen / uitloggen | se connecter / se déconnecter | iniciar sesión / cerrar sesión | accedi / esci | zaloguj / wyloguj | entrar / sair | přihlásit / odhlásit |
| passkey | Passkey | passkey | clé d'accès | llave de acceso | passkey | klucz dostępu | chave de acesso | přístupový klíč |
| site key (API) | Website-Schlüssel | sitesleutel | clé de site | clave del sitio | chiave del sito | klucz witryny | chave do site | klíč webu |
